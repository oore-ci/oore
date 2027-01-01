use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use oore_contract::{
    CreateServiceAccountRequest, CreateServiceAccountResponse, CurrentToken, CurrentTokenApp,
    InviteUserRequest, InviteUserResponse, ListUserProjectsResponse, ListUsersResponse, OkResponse,
    ProjectRole, ReEnableUserResponse, SignedInWith, UpdateUserRoleRequest, UpdateUserRoleResponse,
    User, UserKind, UserProfileResponse, UserProject,
};
use serde::Deserialize;
use sqlx::{QueryBuilder, Row, Sqlite};
use tracing::{info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::{
    EffectiveProjectRole, effective_member_role, resolve_effective_project_role,
};
use crate::rbac::check_permission;
use crate::session::{AuthSource, SessionInfo, TokenGrant};
use crate::util::{
    ApiFailure, ApiResult, bad_request, conflict, forbidden, internal_err, map_store_error,
    not_found, now_unix,
};

/// Nobody can be made an owner this way.
fn require_assignable_role(role: &str) -> Result<(), ApiFailure> {
    if !matches!(role, "admin" | "developer" | "qa_viewer") {
        return Err(bad_request(
            "invalid_role",
            "Role must be admin, developer, or qa_viewer",
        ));
    }
    Ok(())
}

fn row_to_user(row: &sqlx::sqlite::SqliteRow) -> User {
    User {
        id: row.get("id"),
        email: row.get("email"),
        display_name: row.get("display_name"),
        role: row.get("role"),
        status: row.get("status"),
        avatar_url: row.get("avatar_url"),
        kind: UserKind::from_db(row.get::<String, _>("kind").as_str()),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        project_count: None,
    }
}

async fn fetch_user_by_id(state: &AppState, user_id: &str) -> Result<User, ApiFailure> {
    let pool = &state.db;

    let row = sqlx::query(
        "SELECT id, email, display_name, role, status, avatar_url, kind, created_at, updated_at \
         FROM users WHERE id = ?1",
    )
    .bind(user_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to fetch user"))?
    .ok_or_else(|| not_found("user_not_found", "User not found"))?;

    Ok(row_to_user(&row))
}

/// `GET /v1/users/me` — current user profile.
pub async fn get_me(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<UserProfileResponse> {
    let user = fetch_user_by_id(&state, &auth.0.user_id).await?;
    let token = match auth.0.token.as_deref() {
        Some(grant) => Some(describe_token(&state, &auth.0, grant).await?),
        None => None,
    };
    Ok(Json(UserProfileResponse {
        user,
        signed_in_with: Some(match token {
            Some(_) => SignedInWith::ApiToken,
            None => SignedInWith::Session,
        }),
        token,
    }))
}

/// What the caller's token may do, for the caller.
async fn describe_token(
    state: &AppState,
    session: &SessionInfo,
    grant: &TokenGrant,
) -> Result<CurrentToken, ApiFailure> {
    let mut apps = Vec::with_capacity(grant.project_ids.len());
    for id in &grant.project_ids {
        let role = resolve_effective_project_role(
            &state.db,
            &session.user_id,
            &session.role,
            id,
            &session.auth_source,
        )
        .await?;
        let name = match role {
            EffectiveProjectRole::None => None,
            _ => sqlx::query_scalar("SELECT name FROM projects WHERE id = ?1")
                .bind(id)
                .fetch_optional(&state.db)
                .await
                .map_err(map_store_error("Failed to read the token's apps"))?,
        };
        apps.push(CurrentTokenApp {
            id: id.clone(),
            name,
        });
    }
    // A role that never gets an ability cannot use it from a token either.
    let role = oore_contract::TokenAbility::implied_by_role(&session.role);
    let usable = |held: &[oore_contract::TokenAbility]| {
        let held = held.iter().copied();
        held.filter(|ability| role.contains(ability)).collect()
    };
    Ok(CurrentToken {
        id: grant.id.clone(),
        name: grant.name.clone(),
        role: session.role.clone(),
        abilities: usable(&grant.abilities),
        abilities_chosen: grant.abilities_chosen,
        approval_abilities: usable(&grant.approval_abilities),
        apps,
        // `validate_api_token_hash` stands in the largest number for never.
        expires_at: Some(session.expires_at).filter(|at| *at != i64::MAX),
        mcp_only: grant.mcp_only,
    })
}

#[derive(Debug, Deserialize)]
pub struct ListUsersQuery {
    pub q: Option<String>,
    pub sort: Option<String>,
    pub direction: Option<String>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
    pub kind: Option<UserKind>,
}

/// `GET /v1/users` — list users (owner/admin only).
pub async fn list_users(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<ListUsersQuery>,
) -> ApiResult<ListUsersResponse> {
    check_permission(&state.enforcer, &auth.0.role, "users", "read").await?;

    let pool = &state.db;

    let limit = params.limit.unwrap_or(20).clamp(1, 100);
    let offset = params.offset.unwrap_or(0).max(0);
    let search = params.q.as_deref().map(str::trim).filter(|q| !q.is_empty());
    let order = match params.sort.as_deref() {
        Some("email") => "email",
        Some("role") => "role",
        Some("status") => "status",
        _ => "created_at",
    };
    let direction = if params.direction.as_deref() == Some("asc") {
        "ASC"
    } else {
        "DESC"
    };

    let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM users WHERE 1 = 1");
    push_user_filters(&mut count, search, params.kind);
    let total: i64 = count
        .build_query_scalar()
        .fetch_one(pool)
        .await
        .map_err(map_store_error("Failed to list users"))?;

    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT id, email, display_name, role, status, avatar_url, kind, created_at, updated_at, \
         (SELECT COUNT(*) FROM projects p WHERE (users.role IN ('owner', 'admin') \
            OR EXISTS (SELECT 1 FROM project_members pm \
              WHERE pm.project_id = p.id AND pm.user_id = users.id))",
    );
    // An API token limited to chosen apps counts only those.
    if let Some(limit) = crate::session::current_project_limit_sql("p.id") {
        query.push(" AND ").push(limit);
    }
    query.push(") AS project_count FROM users WHERE 1 = 1");
    push_user_filters(&mut query, search, params.kind);
    query
        .push(" ORDER BY ")
        .push(order)
        .push(" ")
        .push(direction)
        .push(", id ASC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);

    let rows = query
        .build()
        .fetch_all(pool)
        .await
        .map_err(map_store_error("Failed to list users"))?;

    let users = rows
        .iter()
        .map(|row| User {
            project_count: Some(row.get("project_count")),
            ..row_to_user(row)
        })
        .collect();

    Ok(Json(ListUsersResponse { users, total }))
}

/// `GET /v1/users/{user_id}/projects` — the apps a user can open (owner/admin
/// only).
pub async fn list_user_projects(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(user_id): Path<String>,
) -> ApiResult<ListUserProjectsResponse> {
    check_permission(&state.enforcer, &auth.0.role, "users", "read").await?;
    let user = fetch_user_by_id(&state, &user_id).await?;

    let mut query = QueryBuilder::<Sqlite>::new(
        "SELECT p.id, p.name, pm.role FROM project_members pm \
         JOIN projects p ON p.id = pm.project_id WHERE pm.user_id = ",
    );
    query.push_bind(&user_id);
    // An API token limited to chosen apps names only those.
    if let Some(limit) = crate::session::current_project_limit_sql("p.id") {
        query.push(" AND ").push(limit);
    }
    query.push(" ORDER BY p.name COLLATE NOCASE, p.id");
    let rows: Vec<(String, String, String)> = query
        .build_query_as()
        .fetch_all(&state.db)
        .await
        .map_err(map_store_error("Failed to list the user's apps"))?;
    // A service account only ever acts through API tokens.
    let acts_through = match user.kind {
        UserKind::Service => AuthSource::ApiToken,
        UserKind::Person => AuthSource::Session,
    };
    let projects = rows
        .into_iter()
        .map(|(project_id, project_name, stored_role)| {
            let stored_role: ProjectRole = stored_role
                .parse()
                .map_err(|_| internal_err("data_error", "Invalid project role in database"))?;
            Ok(UserProject {
                project_id,
                project_name,
                role: effective_member_role(stored_role, &user.role, &acts_through),
            })
        })
        .collect::<Result<Vec<_>, ApiFailure>>()?;
    Ok(Json(ListUserProjectsResponse {
        all_projects: matches!(user.role.as_str(), "owner" | "admin"),
        projects,
    }))
}

fn push_user_filters(
    query: &mut QueryBuilder<Sqlite>,
    search: Option<&str>,
    kind: Option<UserKind>,
) {
    if let Some(search) = search {
        query
            .push(" AND lower(email || ' ' || COALESCE(display_name, '') || ' ' || role || ' ' || status) LIKE ")
            .push_bind(crate::util::like_contains(&search.to_lowercase())).push(" ESCAPE '\\'");
    }
    if let Some(kind) = kind {
        query.push(" AND kind = ").push_bind(kind.as_str());
    }
}

/// Longest service account name.
const SERVICE_ACCOUNT_NAME_MAX: usize = 64;

/// The placeholder address a service account gets. `.invalid` is reserved,
/// so no identity provider or mail server will ever use it.
pub(crate) fn service_account_email(id: &str) -> String {
    format!("service-account+{id}@oore.invalid")
}

/// `POST /v1/service-accounts` — create a service account (owner/admin).
pub async fn create_service_account(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<CreateServiceAccountRequest>,
) -> Result<(StatusCode, Json<CreateServiceAccountResponse>), ApiFailure> {
    check_permission(&state.enforcer, &auth.0.role, "users", "write").await?;
    auth.require_admin_or_above()?;

    let name = req.name.trim();
    if name.is_empty() || name.chars().count() > SERVICE_ACCOUNT_NAME_MAX {
        return Err(bad_request(
            "invalid_name",
            format!(
                "Give the service account a name of 1 to {SERVICE_ACCOUNT_NAME_MAX} characters"
            ),
        ));
    }
    let role = req.role.as_str();
    require_assignable_role(role)?;
    if role == "admin" {
        auth.require_owner()?;
    }

    let pool = &state.db;
    let taken: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM users WHERE kind = 'service' AND lower(display_name) = lower(?1)",
    )
    .bind(name)
    .fetch_one(pool)
    .await
    .map_err(map_store_error("Failed to create service account"))?;
    if taken > 0 {
        return Err(conflict(
            "service_account_exists",
            format!("A service account named {name} already exists"),
        ));
    }

    let id = Uuid::new_v4().to_string();
    let now = now_unix();
    sqlx::query(
        "INSERT INTO users (id, email, oidc_subject, display_name, role, status, kind, invited_by, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'active', 'service', ?6, ?7, ?7)",
    )
    .bind(&id)
    .bind(service_account_email(&id))
    .bind(format!("service-account:{id}"))
    .bind(name)
    .bind(role)
    .bind(&auth.0.user_id)
    .bind(now)
    .execute(pool)
    .await
    .map_err(map_store_error("Failed to create service account"))?;

    let details = serde_json::json!({ "name": name, "role": role }).to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "service_account_created",
        "user",
        Some(&id),
        Some(&details),
    )
    .await;
    info!(user_id = %id, role = %role, "service account created");

    let user = fetch_user_by_id(&state, &id).await?;
    Ok((
        StatusCode::CREATED,
        Json(CreateServiceAccountResponse { user }),
    ))
}

/// `POST /v1/users/invite` — invite a user (owner/admin only).
pub async fn invite_user(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<InviteUserRequest>,
) -> Result<(StatusCode, Json<InviteUserResponse>), ApiFailure> {
    check_permission(&state.enforcer, &auth.0.role, "users", "invite").await?;

    let email = req.email.trim();
    if email.is_empty() || !email.contains('@') || email.len() > 256 {
        return Err(bad_request("invalid_email", "Invalid email address"));
    }

    let role = req.role.as_str();
    require_assignable_role(role)?;

    // Only the owner can invite admins, as with promoting a user to admin
    if role == "admin" {
        auth.require_owner()?;
    }

    let pool = &state.db;

    let user_id = Uuid::new_v4().to_string();
    let now = now_unix();

    // Sign-in matches an email whatever its case, so one address is one
    // account. Checked by the insert itself: two invitations at the same
    // moment cannot both find the address free.
    let invited = sqlx::query(
        "INSERT INTO users (id, email, oidc_subject, display_name, role, status, invited_by, created_at, updated_at) \
         SELECT ?1, ?2, ?3, ?4, ?5, 'invited', ?6, ?7, ?7 \
         WHERE NOT EXISTS (SELECT 1 FROM users WHERE lower(email) = lower(?2))",
    )
    .bind(&user_id)
    .bind(email)
    .bind(format!("pending-{user_id}")) // placeholder oidc_subject until first login
    .bind(email)
    .bind(role)
    .bind(&auth.0.user_id)
    .bind(now)
    .execute(pool)
    .await
    .map_err(map_store_error("Failed to create user"))?;
    if invited.rows_affected() == 0 {
        return Err(conflict(
            "email_exists",
            "A user with this email already exists",
        ));
    }

    let details = serde_json::json!({
        "email": email,
        "role": role,
        "invited_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "user_invited",
        "user",
        Some(&user_id),
        Some(&details),
    )
    .await;

    info!(email = %email, role = %role, invited_by = %auth.0.email, "user invited");

    let user = User {
        id: user_id,
        email: email.to_string(),
        display_name: None,
        role: role.to_string(),
        status: "invited".to_string(),
        avatar_url: None,
        kind: UserKind::Person,
        created_at: now,
        updated_at: now,
        project_count: None,
    };

    Ok((StatusCode::CREATED, Json(InviteUserResponse { user })))
}

/// The role and status of a user the caller may manage: never the owner, which
/// is refused with `owner_refusal`, and an admin only for the owner.
async fn load_manageable_user(
    pool: &sqlx::SqlitePool,
    auth: &AuthUser,
    user_id: &str,
    owner_refusal: ApiFailure,
) -> Result<(String, String), ApiFailure> {
    let (role, status): (String, String) =
        sqlx::query_as("SELECT role, status FROM users WHERE id = ?1")
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .map_err(map_store_error("Failed to look up user"))?
            .ok_or_else(|| not_found("user_not_found", "User not found"))?;
    if role == "owner" {
        return Err(owner_refusal);
    }
    if role == "admin" {
        auth.require_owner()?;
    }
    Ok((role, status))
}

/// `PATCH /v1/users/{user_id}/role` — change a user's role (owner/admin only).
pub async fn update_user_role(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(user_id): Path<String>,
    Json(req): Json<UpdateUserRoleRequest>,
) -> ApiResult<UpdateUserRoleResponse> {
    check_permission(&state.enforcer, &auth.0.role, "users", "write").await?;

    let role = req.role.as_str();
    require_assignable_role(role)?;

    // Only the owner can promote users to admin
    if role == "admin" {
        auth.require_owner()?;
    }

    let pool = &state.db;

    let (current_role, _) = load_manageable_user(
        pool,
        &auth,
        &user_id,
        forbidden("cannot_change_owner", "The owner role cannot be changed"),
    )
    .await?;

    let now = now_unix();
    sqlx::query("UPDATE users SET role = ?1, updated_at = ?2 WHERE id = ?3")
        .bind(role)
        .bind(now)
        .bind(&user_id)
        .execute(pool)
        .await
        .map_err(map_store_error("Failed to update user role"))?;

    let details = serde_json::json!({
        "from_role": current_role,
        "to_role": role,
        "changed_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "role_changed",
        "user",
        Some(&user_id),
        Some(&details),
    )
    .await;

    info!(user_id = %user_id, from = %current_role, to = %role, "user role changed");
    let user = fetch_user_by_id(&state, &user_id).await?;
    Ok(Json(UpdateUserRoleResponse { user }))
}

/// `DELETE /v1/users/{user_id}` — soft-delete (disable) a user (owner/admin only).
pub async fn delete_user(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(user_id): Path<String>,
) -> ApiResult<OkResponse> {
    check_permission(&state.enforcer, &auth.0.role, "users", "delete").await?;

    if auth.0.user_id == user_id {
        return Err(bad_request(
            "cannot_delete_self",
            "You cannot disable your own account",
        ));
    }

    let pool = &state.db;

    load_manageable_user(
        pool,
        &auth,
        &user_id,
        forbidden(
            "cannot_delete_owner",
            "The owner account cannot be disabled",
        ),
    )
    .await?;

    let now = now_unix();
    let mut transaction = pool
        .begin()
        .await
        .map_err(map_store_error("Failed to disable user"))?;
    sqlx::query("UPDATE users SET status = 'disabled', updated_at = ?1 WHERE id = ?2")
        .bind(now)
        .bind(&user_id)
        .execute(&mut *transaction)
        .await
        .map_err(map_store_error("Failed to disable user"))?;

    let revoked_tokens = sqlx::query(
        "UPDATE api_tokens SET revoked_at = ?1 WHERE created_by = ?2 AND revoked_at IS NULL",
    )
    .bind(now)
    .bind(&user_id)
    .execute(&mut *transaction)
    .await
    .map_err(map_store_error("Failed to disable user"))?
    .rows_affected();

    let revoked_sessions = sqlx::query("DELETE FROM sessions WHERE user_id = ?1")
        .bind(&user_id)
        .execute(&mut *transaction)
        .await
        .map_err(map_store_error("Failed to disable user"))?
        .rows_affected();

    // Disabling is never refused for this: it is how access is taken away.
    let apps_without_a_maintainer =
        crate::project_members::apps_without_a_maintainer(&mut transaction, &user_id)
            .await
            .map_err(map_store_error("Failed to disable user"))?;

    transaction
        .commit()
        .await
        .map_err(map_store_error("Failed to disable user"))?;

    if !apps_without_a_maintainer.is_empty() {
        warn!(
            user_id = %user_id,
            apps = ?apps_without_a_maintainer,
            "apps this disabled user maintains have no maintainer who can act; the owner and admins still manage them"
        );
    }
    let details = serde_json::json!({
        "disabled_by": auth.0.email,
        "apps_without_a_maintainer": apps_without_a_maintainer,
        "revoked_api_tokens": revoked_tokens,
        "revoked_sessions": revoked_sessions,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "user_disabled",
        "user",
        Some(&user_id),
        Some(&details),
    )
    .await;

    info!(user_id = %user_id, disabled_by = %auth.0.email, "user disabled");

    Ok(Json(OkResponse { ok: true }))
}

/// `POST /v1/users/{user_id}/enable` — re-enable a disabled user (owner/admin only).
pub async fn re_enable_user(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(user_id): Path<String>,
) -> ApiResult<ReEnableUserResponse> {
    check_permission(&state.enforcer, &auth.0.role, "users", "enable").await?;

    if auth.0.user_id == user_id {
        return Err(bad_request(
            "cannot_enable_self",
            "You cannot re-enable your own account",
        ));
    }

    let pool = &state.db;

    let (_, current_status) = load_manageable_user(
        pool,
        &auth,
        &user_id,
        forbidden(
            "cannot_enable_owner",
            "The owner account cannot be re-enabled this way",
        ),
    )
    .await?;

    if current_status != "disabled" {
        return Err(conflict("not_disabled", "User is not currently disabled"));
    }

    // Someone who never signed in goes back to invited, so their first
    // sign-in links them by email.
    let now = now_unix();
    sqlx::query(
        "UPDATE users SET updated_at = ?1, \
         status = CASE WHEN oidc_subject = 'pending-' || id THEN 'invited' ELSE 'active' END \
         WHERE id = ?2",
    )
    .bind(now)
    .bind(&user_id)
    .execute(pool)
    .await
    .map_err(map_store_error("Failed to enable user"))?;

    let details = serde_json::json!({
        "enabled_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        pool,
        Some(&auth.0.user_id),
        "user_enabled",
        "user",
        Some(&user_id),
        Some(&details),
    )
    .await;

    info!(user_id = %user_id, enabled_by = %auth.0.email, "user re-enabled");
    let user = fetch_user_by_id(&state, &user_id).await?;
    Ok(Json(ReEnableUserResponse { user }))
}

#[cfg(test)]
mod service_account_tests {
    use serde_json::{Value, json};

    struct Daemon {
        inner: crate::store::test_db::TestDaemon,
        owner: String,
        developer: String,
    }

    impl std::ops::Deref for Daemon {
        type Target = crate::store::test_db::TestDaemon;
        fn deref(&self) -> &Self::Target {
            &self.inner
        }
    }

    impl Daemon {
        async fn call(&self, method: &str, token: &str, path: &str, body: Value) -> (u16, Value) {
            let body = matches!(method, "POST" | "PATCH").then_some(body);
            self.inner.request(method, Some(token), path, body).await
        }
    }

    async fn daemon() -> Daemon {
        let inner = crate::store::test_db::TestDaemon::start(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('own', 'owner@example.com', 'own', 'owner', 0, 0), \
                    ('dev', 'dev@example.com', 'dev', 'developer', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Kite', 'own', 0, 0), ('p2', 'Coin', 'own', 0, 0)",
        ])
        .await;
        let owner = inner.session("own").await;
        let developer = inner.session("dev").await;
        Daemon {
            inner,
            owner,
            developer,
        }
    }

    fn project_ids(list: &Value) -> Vec<String> {
        let mut ids: Vec<String> = list["projects"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap().to_string())
            .collect();
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn a_service_account_owns_tokens_that_act_as_it() {
        let d = daemon().await;

        // Only owners and admins make service accounts.
        let (status, _) = d
            .call(
                "POST",
                &d.developer,
                "/v1/service-accounts",
                json!({"name": "deploy-bot", "role": "developer"}),
            )
            .await;
        assert_eq!(status, 403);

        let (status, created) = d
            .call(
                "POST",
                &d.owner,
                "/v1/service-accounts",
                json!({"name": "deploy-bot", "role": "developer"}),
            )
            .await;
        assert_eq!(status, 201, "{created}");
        let account = created["user"]["id"].as_str().unwrap().to_string();
        assert_eq!(created["user"]["kind"], "service");
        assert_eq!(created["user"]["display_name"], "deploy-bot");

        // Names are unique among service accounts.
        let (status, _) = d
            .call(
                "POST",
                &d.owner,
                "/v1/service-accounts",
                json!({"name": "Deploy-Bot", "role": "qa_viewer"}),
            )
            .await;
        assert_eq!(status, 409);

        // Users can be listed by kind.
        let (_, people) = d
            .call("GET", &d.owner, "/v1/users?kind=person", json!({}))
            .await;
        assert_eq!(people["total"], 2);
        let (_, services) = d
            .call("GET", &d.owner, "/v1/users?kind=service", json!({}))
            .await;
        assert_eq!(services["total"], 1);
        assert_eq!(services["users"][0]["id"], account.as_str());

        // Give it one app.
        sqlx::query(
            "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
             VALUES ('m1', 'p1', ?1, 'developer', 'own', 0, 0)",
        )
        .bind(&account)
        .execute(&d.pool)
        .await
        .unwrap();

        // Its token cannot outrank it.
        let (status, _) = d
            .call(
                "POST",
                &d.owner,
                "/v1/api-tokens",
                json!({"name": "ci", "role": "admin", "service_account_id": account}),
            )
            .await;
        assert_eq!(status, 400);
        // A developer cannot make tokens for it.
        let (status, _) = d
            .call(
                "POST",
                &d.developer,
                "/v1/api-tokens",
                json!({"name": "ci", "role": "developer", "service_account_id": account}),
            )
            .await;
        assert_eq!(status, 403);

        let (status, token) = d
            .call(
                "POST",
                &d.owner,
                "/v1/api-tokens",
                json!({"name": "ci", "role": "developer", "service_account_id": account}),
            )
            .await;
        assert_eq!(status, 200, "{token}");
        let token = token["token"].as_str().unwrap().to_string();

        // The token acts as the service account and sees only its app.
        let (status, me) = d.call("GET", &token, "/v1/users/me", json!({})).await;
        assert_eq!(status, 200, "{me}");
        assert_eq!(me["user"]["id"], account.as_str());
        assert_eq!(me["user"]["kind"], "service");
        let (status, projects) = d.call("GET", &token, "/v1/projects", json!({})).await;
        assert_eq!(status, 200, "{projects}");
        assert_eq!(project_ids(&projects), vec!["p1".to_string()]);

        // The token list says whose token it is and who made it.
        let (_, tokens) = d.call("GET", &d.owner, "/v1/api-tokens", json!({})).await;
        let listed = &tokens["tokens"][0];
        assert_eq!(listed["service_account"], true);
        assert_eq!(listed["created_by"], account.as_str());
        assert_eq!(listed["created_by_email"], "deploy-bot");
        assert_eq!(listed["issued_by_email"], "owner@example.com");

        // The audit log names the account as a service account.
        crate::store::write_audit_log(&d.pool, Some(&account), "test_action", "test", None, None)
            .await
            .unwrap();
        let (_, log) = d.call("GET", &d.owner, "/v1/audit-logs", json!({})).await;
        let entry = log["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["action"] == "test_action")
            .unwrap_or_else(|| panic!("{log}"));
        assert_eq!(entry["actor_kind"], "service");
        assert_eq!(entry["actor_name"], "deploy-bot");

        // Disabling the account stops its tokens at once.
        let (status, _) = d
            .call(
                "DELETE",
                &d.owner,
                &format!("/v1/users/{account}"),
                json!({}),
            )
            .await;
        assert_eq!(status, 200);
        let (status, _) = d.call("GET", &token, "/v1/users/me", json!({})).await;
        assert_eq!(status, 401);
        let (status, _) = d
            .call(
                "POST",
                &d.owner,
                "/v1/api-tokens",
                json!({"name": "again", "role": "developer", "service_account_id": account}),
            )
            .await;
        assert_eq!(status, 409);
    }

    #[tokio::test]
    async fn a_service_account_cannot_sign_in() {
        let d = daemon().await;
        let (_, created) = d
            .call(
                "POST",
                &d.owner,
                "/v1/service-accounts",
                json!({"name": "bot", "role": "qa_viewer"}),
            )
            .await;
        let account = created["user"]["id"].as_str().unwrap().to_string();
        assert!(
            created["user"]["email"]
                .as_str()
                .unwrap()
                .ends_with("@oore.invalid")
        );

        // Even a session row made behind the daemon's back is not honoured.
        let sessions = crate::session::SessionStore::new(d.pool.clone());
        let session = sessions.create_session(&account, 3600).await.unwrap().0;
        let (status, _) = d.call("GET", &session, "/v1/users/me", json!({})).await;
        assert_eq!(status, 401);

        // Only the owner makes admin service accounts.
        sqlx::query("UPDATE users SET role = 'admin' WHERE id = 'dev'")
            .execute(&d.pool)
            .await
            .unwrap();
        let (status, _) = d
            .call(
                "POST",
                &d.developer,
                "/v1/service-accounts",
                json!({"name": "admin-bot", "role": "admin"}),
            )
            .await;
        assert_eq!(status, 403);
        let (status, _) = d
            .call(
                "POST",
                &d.developer,
                "/v1/service-accounts",
                json!({"name": "dev-bot", "role": "developer"}),
            )
            .await;
        assert_eq!(status, 201);
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    struct Daemon(crate::store::test_db::TestDaemon);

    impl std::ops::Deref for Daemon {
        type Target = crate::store::test_db::TestDaemon;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl Daemon {
        async fn send(&self, method: &str, token: &str, path: &str, body: Value) -> (u16, Value) {
            self.request(method, Some(token), path, Some(body)).await
        }

        async fn set_role(&self, token: &str, user_id: &str, role: &str) -> (u16, Value) {
            let path = format!("/v1/users/{user_id}/role");
            self.send("PATCH", token, &path, json!({ "role": role }))
                .await
        }

        async fn invite(&self, token: &str, email: &str, role: &str) -> (u16, Value) {
            let body = json!({ "email": email, "role": role });
            self.send("POST", token, "/v1/users/invite", body).await
        }

        /// Everyone, as `id/role/status`, or the email for someone invited here.
        async fn users(&self) -> Vec<String> {
            sqlx::query_scalar(
                "SELECT CASE WHEN length(id) > 3 THEN email ELSE id END || '/' || role || '/' || status \
                 FROM users ORDER BY created_at, id",
            )
            .fetch_all(&self.pool)
            .await
            .unwrap()
        }
    }

    async fn daemon() -> Daemon {
        Daemon(
            crate::store::test_db::TestDaemon::start_with_setup(
                &[
                    "INSERT INTO users (id, email, oidc_subject, role, status, created_at, updated_at) \
                     VALUES ('own', 'own@example.com', 'own', 'owner', 'active', 1, 0), \
                            ('adm', 'adm@example.com', 'adm', 'admin', 'active', 2, 0), \
                            ('ad2', 'ad2@example.com', 'ad2', 'admin', 'active', 3, 0), \
                            ('dev', 'dev@example.com', 'dev', 'developer', 'active', 4, 0), \
                            ('tst', 'tst@example.com', 'tst', 'qa_viewer', 'active', 5, 0), \
                            ('new', 'new@example.com', 'pending-new', 'developer', 'invited', 6, 0)",
                ],
                Some(None),
            )
            .await,
        )
    }

    #[tokio::test]
    async fn nobody_gives_a_role_above_their_own() {
        let d = daemon().await;
        let owner = d.session("own").await;
        let admin = d.session("adm").await;
        let manage = json!({"name": "a", "role": "admin", "abilities": ["read", "manage"]});
        let (_, admin_token) = d.send("POST", &owner, "/v1/api-tokens", manage).await;
        let build = json!({"name": "b", "role": "owner", "abilities": ["read", "build"]});
        let (_, build_token) = d.send("POST", &owner, "/v1/api-tokens", build).await;
        let before = d.users().await;

        for (who, token, roles) in [
            ("a developer", d.session("dev").await, &["qa_viewer"][..]),
            ("a tester", d.session("tst").await, &["qa_viewer"]),
            ("an admin", admin.clone(), &["admin", "owner"]),
            (
                "an owner's admin token",
                admin_token["token"].as_str().unwrap().to_string(),
                &["admin", "owner"],
            ),
            (
                "an owner's token that may not manage",
                build_token["token"].as_str().unwrap().to_string(),
                &["qa_viewer"],
            ),
            // There is one owner.
            ("the owner", owner.clone(), &["owner"]),
        ] {
            for role in roles {
                let expected = if *role == "owner" { 400 } else { 403 };
                let (status, answer) = d.invite(&token, "x@example.com", role).await;
                assert_eq!(status, expected, "{who} invites {role}: {answer}");
                for target in ["dev", "tst"] {
                    let (status, answer) = d.set_role(&token, target, role).await;
                    assert_eq!(status, expected, "{who} makes {target} {role}: {answer}");
                }
            }
        }
        assert_eq!(d.users().await, before);

        // What each may give.
        let (status, invited) = d.invite(&admin, "a@example.com", "developer").await;
        assert_eq!(status, 201, "{invited}");
        assert_eq!(invited["user"]["status"], "invited");
        assert_eq!(d.invite(&owner, "o@example.com", "admin").await.0, 201);
        assert_eq!(d.set_role(&admin, "tst", "developer").await.0, 200);
        assert_eq!(d.set_role(&owner, "dev", "admin").await.0, 200);
        let mut after = d.users().await;
        after.sort();
        assert_eq!(
            after,
            [
                "a@example.com/developer/invited",
                "ad2/admin/active",
                "adm/admin/active",
                "dev/admin/active",
                "new/developer/invited",
                "o@example.com/admin/invited",
                "own/owner/active",
                "tst/developer/active",
            ]
        );
    }

    #[tokio::test]
    async fn an_admin_cannot_touch_an_admin_and_nobody_the_owner() {
        let d = daemon().await;
        let owner = d.session("own").await;
        let admin = d.session("adm").await;
        let before = d.users().await;
        for (who, token, target) in [
            ("an admin", &admin, "own"),
            ("an admin", &admin, "ad2"),
            // Nor step down, which only the owner can undo.
            ("an admin", &admin, "adm"),
            ("the owner", &owner, "own"),
        ] {
            for role in ["developer", "qa_viewer"] {
                let (status, answer) = d.set_role(token, target, role).await;
                assert_eq!(status, 403, "{who} makes {target} {role}: {answer}");
            }
            let path = format!("/v1/users/{target}");
            let (status, answer) = d.send("DELETE", token, &path, Value::Null).await;
            // Nobody disables their own account.
            let expected = if target == "ad2" || (target == "own" && who == "an admin") {
                403
            } else {
                400
            };
            assert_eq!(status, expected, "{who} disables {target}: {answer}");
        }
        assert_eq!(d.users().await, before);

        // The owner may do to an admin what an admin may not.
        assert_eq!(
            d.send("DELETE", &owner, "/v1/users/ad2", Value::Null)
                .await
                .0,
            200
        );
        let enable = "/v1/users/ad2/enable";
        assert_eq!(d.send("POST", &admin, enable, Value::Null).await.0, 403);
        assert!(d.users().await.contains(&"ad2/admin/disabled".to_string()));
        assert_eq!(d.send("POST", &owner, enable, Value::Null).await.0, 200);
        assert_eq!(d.set_role(&owner, "ad2", "developer").await.0, 200);
        assert!(
            d.users()
                .await
                .contains(&"ad2/developer/active".to_string())
        );
    }

    #[tokio::test]
    async fn an_invitation_never_changes_an_account_that_exists() {
        let d = daemon().await;
        let owner = d.session("own").await;
        let before = d.users().await;
        for email in [
            "dev@example.com",
            "new@example.com",
            "DEV@example.com",
            " dev@example.com ",
            "\tNew@Example.com\n",
        ] {
            let (status, answer) = d.invite(&owner, email, "admin").await;
            assert_eq!(status, 409, "{answer}");
            assert_eq!(answer["code"], "email_exists");
        }
        for email in ["", "  ", "not-an-address"] {
            let (status, answer) = d.invite(&owner, email, "developer").await;
            assert_eq!(status, 400, "{answer}");
            assert_eq!(answer["code"], "invalid_email");
        }
        assert_eq!(d.users().await, before);

        // A new address keeps its capitals, but not the space around it.
        let (status, answer) = d.invite(&owner, " Mina@Example.com ", "developer").await;
        assert_eq!(status, 201, "{answer}");
        assert_eq!(answer["user"]["email"], "Mina@Example.com");
        let stored: String = sqlx::query_scalar(
            "SELECT email FROM users WHERE oidc_subject = 'pending-' || id AND id != 'new'",
        )
        .fetch_one(&d.pool)
        .await
        .unwrap();
        assert_eq!(stored, "Mina@Example.com");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn two_invitations_at_once_make_one_account() {
        let d = daemon().await;
        let owner = d.session("own").await;
        for round in 0..10 {
            let lower = format!("pair{round}@example.com");
            let upper = format!("PAIR{round}@example.com");
            let (one, two) = tokio::join!(
                d.invite(&owner, &lower, "developer"),
                d.invite(&owner, &upper, "developer"),
            );
            let mut answers = [one.0, two.0];
            answers.sort_unstable();
            assert_eq!(answers, [201, 409], "round {round}");
        }
    }

    #[tokio::test]
    async fn a_demoted_admin_loses_admin_rights_at_once_but_stays_signed_in() {
        let d = daemon().await;
        let admin = d.session("adm").await;
        let (status, token) = d
            .send(
                "POST",
                &admin,
                "/v1/api-tokens",
                json!({"name": "ops", "role": "admin", "abilities": ["read", "manage"]}),
            )
            .await;
        assert_eq!(status, 200, "{token}");
        let credentials = [admin, token["token"].as_str().unwrap().to_string()];
        for credential in &credentials {
            assert_eq!(d.get(credential, "/v1/users").await.0, 200);
        }

        let owner = d.session("own").await;
        assert_eq!(d.set_role(&owner, "adm", "developer").await.0, 200);

        for credential in &credentials {
            assert_eq!(d.get(credential, "/v1/users").await.0, 403);
            assert_eq!(
                d.invite(credential, "x@example.com", "qa_viewer").await.0,
                403
            );
            let (status, me) = d.get(credential, "/v1/users/me").await;
            assert_eq!(status, 200, "{me}");
            assert_eq!(me["user"]["role"], "developer");
        }
    }

    #[tokio::test]
    async fn disabling_a_person_ends_their_sign_ins_for_good() {
        let d = daemon().await;
        let admin = d.session("adm").await;
        let session = d.session("dev").await;
        let (status, token) = d
            .send("POST", &session, "/v1/api-tokens", json!({"name": "ci"}))
            .await;
        assert_eq!(status, 200, "{token}");
        let credentials = [session, token["token"].as_str().unwrap().to_string()];
        for credential in &credentials {
            assert_eq!(d.get(credential, "/v1/users/me").await.0, 200);
        }

        let disable = async |id: &str| {
            let path = format!("/v1/users/{id}");
            d.send("DELETE", &admin, &path, Value::Null).await.0
        };
        let enable = async |id: &str| {
            let path = format!("/v1/users/{id}/enable");
            d.send("POST", &admin, &path, Value::Null).await
        };
        assert_eq!(disable("dev").await, 200);
        for credential in &credentials {
            assert_eq!(d.get(credential, "/v1/users/me").await.0, 401);
        }

        // Restored, they sign in again: what they had stays revoked.
        let (status, restored) = enable("dev").await;
        assert_eq!(status, 200, "{restored}");
        assert_eq!(restored["user"]["status"], "active");
        for credential in &credentials {
            assert_eq!(d.get(credential, "/v1/users/me").await.0, 401);
        }
        let fresh = d.session("dev").await;
        assert_eq!(d.get(&fresh, "/v1/users/me").await.0, 200);
        // Nobody else was signed out.
        assert_eq!(d.get(&admin, "/v1/users/me").await.0, 200);

        // Someone who never signed in goes back to invited.
        assert_eq!(disable("new").await, 200);
        assert_eq!(enable("new").await.1["user"]["status"], "invited");
    }

    #[tokio::test]
    async fn disabling_the_last_maintainer_is_allowed_and_names_the_apps_left_without_one() {
        let d = daemon().await;
        for sql in [
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Kite', 'own', 0, 0), ('p2', 'Coin', 'own', 0, 0)",
            // Kite has nobody else. Coin has a second maintainer.
            "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
             VALUES ('m1', 'p1', 'dev', 'maintainer', 'own', 0, 0), \
                    ('m2', 'p1', 'tst', 'maintainer', 'own', 0, 0), \
                    ('m3', 'p2', 'dev', 'maintainer', 'own', 0, 0), \
                    ('m4', 'p2', 'new', 'maintainer', 'own', 0, 0)",
        ] {
            sqlx::query(sql).execute(&d.pool).await.unwrap();
        }
        let admin = d.session("adm").await;

        // Taking access away is never refused.
        let (status, answer) = d.send("DELETE", &admin, "/v1/users/dev", Value::Null).await;
        assert_eq!(status, 200, "{answer}");
        // A tester is a viewer everywhere, so Kite has no maintainer now.
        let details: String = sqlx::query_scalar(
            "SELECT details FROM audit_logs WHERE action = 'user_disabled' AND resource_id = 'dev'",
        )
        .fetch_one(&d.pool)
        .await
        .unwrap();
        let details: Value = serde_json::from_str(&details).unwrap();
        assert_eq!(details["apps_without_a_maintainer"], json!(["p1"]));

        // An admin still manages the app and names the next maintainer.
        let body = json!({"user_id": "new", "role": "maintainer"});
        let (status, added) = d
            .send("POST", &admin, "/v1/projects/p1/members", body)
            .await;
        assert_eq!(status, 201, "{added}");

        // Someone who maintains nothing leaves no app behind.
        let (status, _) = d.send("DELETE", &admin, "/v1/users/tst", Value::Null).await;
        assert_eq!(status, 200);
        let details: String = sqlx::query_scalar(
            "SELECT details FROM audit_logs WHERE action = 'user_disabled' AND resource_id = 'tst'",
        )
        .fetch_one(&d.pool)
        .await
        .unwrap();
        let details: Value = serde_json::from_str(&details).unwrap();
        assert_eq!(details["apps_without_a_maintainer"], json!([]));
    }
}
