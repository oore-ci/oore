use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use oore_contract::{
    AddProjectMemberRequest, AddProjectMemberResponse, ListProjectMemberCandidatesResponse,
    ListProjectMembersResponse, ProjectMember, ProjectMemberCandidate, ProjectRole,
    RemoveProjectMemberResponse, UpdateProjectMemberRequest, UpdateProjectMemberResponse,
};
use sqlx::{Row, SqlitePool};
use tracing::{error, info};
use uuid::Uuid;

use crate::AppState;
use crate::environments::forget_approver;
use crate::extractors::AuthUser;
use crate::project_rbac::{ProjectPermission, effective_member_role};
use crate::session::AuthSource;
use crate::util::{
    ApiFailure, ApiResult, bad_request, conflict, internal_err, map_store_error, not_found,
    now_unix,
};

fn row_to_project_member(row: &sqlx::sqlite::SqliteRow) -> Result<ProjectMember, String> {
    let role_str: String = row.get("role");
    let role: ProjectRole = role_str.parse()?;

    Ok(ProjectMember {
        id: row.get("id"),
        project_id: row.get("project_id"),
        user_id: row.get("user_id"),
        role,
        user_email: row.get("user_email"),
        user_role: row.get("user_role"),
        user_display_name: row.get("user_display_name"),
        user_avatar_url: row.get("user_avatar_url"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    })
}

/// `GET /v1/projects/{project_id}/members` — list project members.
pub async fn list_project_members(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> ApiResult<ListProjectMembersResponse> {
    let pool = state.db.clone();

    crate::project_rbac::require_project_access(
        &pool,
        &auth.0,
        &project_id,
        ProjectPermission::Read,
    )
    .await?;

    let rows = sqlx::query(
        "SELECT pm.id, pm.project_id, pm.user_id, pm.role, pm.created_at, pm.updated_at, \
                u.email AS user_email, u.role AS user_role, \
                u.display_name AS user_display_name, u.avatar_url AS user_avatar_url \
         FROM project_members pm \
         JOIN users u ON u.id = pm.user_id \
         WHERE pm.project_id = ?1 \
         ORDER BY pm.created_at ASC",
    )
    .bind(&project_id)
    .fetch_all(&pool)
    .await
    .map_err(map_store_error("Failed to list project members"))?;

    let members: Vec<ProjectMember> = rows
        .iter()
        .filter_map(|row| row_to_project_member(row).ok())
        .collect();

    Ok(Json(ListProjectMembersResponse { members }))
}

async fn require_manage_members_and_project(
    pool: &SqlitePool,
    auth: &AuthUser,
    project_id: &str,
) -> Result<(), ApiFailure> {
    crate::project_rbac::require_project_access(
        pool,
        &auth.0,
        project_id,
        ProjectPermission::ManageMembers,
    )
    .await?;

    crate::project_rbac::require_project_exists(pool, project_id).await?;
    Ok(())
}

/// `GET /v1/projects/{project_id}/members/candidates` — list users eligible for project access.
pub async fn list_project_member_candidates(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    AxumPath(project_id): AxumPath<String>,
) -> ApiResult<ListProjectMemberCandidatesResponse> {
    let pool = state.db.clone();
    require_manage_members_and_project(&pool, &auth, &project_id).await?;

    let rows = sqlx::query(
        "SELECT u.id, u.email, u.display_name, u.role, u.status \
         FROM users u \
         WHERE u.role IN ('developer', 'qa_viewer') \
           AND u.status IN ('active', 'invited') \
           AND NOT EXISTS ( \
               SELECT 1 FROM project_members pm \
               WHERE pm.project_id = ?1 AND pm.user_id = u.id \
           ) \
         ORDER BY COALESCE(NULLIF(u.display_name, ''), u.email) COLLATE NOCASE ASC, u.id ASC",
    )
    .bind(&project_id)
    .fetch_all(&pool)
    .await
    .map_err(map_store_error("Failed to list eligible project members"))?;

    let candidates = rows
        .iter()
        .map(|row| ProjectMemberCandidate {
            id: row.get("id"),
            email: row.get("email"),
            display_name: row.get("display_name"),
            role: row.get("role"),
            status: row.get("status"),
        })
        .collect();

    Ok(Json(ListProjectMemberCandidatesResponse { candidates }))
}

/// `POST /v1/projects/{project_id}/members` — add a member to a project.
pub async fn add_project_member(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    AxumPath(project_id): AxumPath<String>,
    Json(req): Json<AddProjectMemberRequest>,
) -> Result<(StatusCode, Json<AddProjectMemberResponse>), ApiFailure> {
    let pool = state.db.clone();
    require_manage_members_and_project(&pool, &auth, &project_id).await?;

    // Invited users can be assigned before their first sign-in; disabled users
    // remain ineligible until re-enabled.
    let target_user = sqlx::query("SELECT id, email, display_name, avatar_url, role FROM users WHERE id = ?1 AND status IN ('active', 'invited')")
        .bind(&req.user_id)
        .fetch_optional(&pool)
        .await
        .map_err(map_store_error("Failed to verify user"))?
        .ok_or_else(|| bad_request("invalid_user", "User not found or not eligible for project access"))?;

    let target_instance_role: String = target_user.get("role");
    // owner/admin don't need project membership (they have implicit full access)
    if target_instance_role == "owner" || target_instance_role == "admin" {
        return Err(bad_request(
            "invalid_user",
            "Owner and admin users already have full access to all projects",
        ));
    }
    if target_instance_role == "qa_viewer" && req.role != ProjectRole::Viewer {
        return Err(bad_request(
            "invalid_project_role",
            "QA Viewer users can only be assigned the Viewer project role",
        ));
    }

    let already_member: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 FROM project_members WHERE project_id = ?1 AND user_id = ?2",
    )
    .bind(&project_id)
    .bind(&req.user_id)
    .fetch_one(&pool)
    .await
    .map_err(map_store_error("Failed to check membership"))?;

    if already_member {
        return Err(conflict(
            "already_member",
            "User is already a member of this project",
        ));
    }

    let now = now_unix();
    let member_id = Uuid::new_v4().to_string();

    sqlx::query(
        "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
    )
    .bind(&member_id)
    .bind(&project_id)
    .bind(&req.user_id)
    .bind(req.role.to_string())
    .bind(&auth.0.user_id)
    .bind(now)
    .execute(&pool)
    .await
    .map_err(map_store_error("Failed to add project member"))?;

    let details = serde_json::json!({
        "added_user_id": req.user_id,
        "role": req.role.to_string(),
        "added_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "project_member_added",
        "project",
        Some(&project_id),
        Some(&details),
    )
    .await;

    info!(project_id = %project_id, user_id = %req.user_id, role = %req.role, "project member added");

    let member = ProjectMember {
        id: member_id,
        project_id,
        user_id: req.user_id,
        role: req.role,
        user_email: target_user.get("email"),
        user_role: target_instance_role,
        user_display_name: target_user.get("display_name"),
        user_avatar_url: target_user.get("avatar_url"),
        created_at: now,
        updated_at: now,
    };

    Ok((
        StatusCode::CREATED,
        Json(AddProjectMemberResponse { member }),
    ))
}

/// Whether `user_id` is the only maintainer of the project who can act as one.
/// A disabled person cannot sign in, a tester is a viewer everywhere, and a
/// service account acts with API tokens, which are developers at most.
async fn is_last_maintainer(
    connection: &mut sqlx::SqliteConnection,
    project_id: &str,
    user_id: &str,
) -> sqlx::Result<bool> {
    let acting = acting_maintainers(connection, project_id).await?;
    Ok(acting.len() == 1 && acting[0] == user_id)
}

/// The maintainers of the project who can act as one.
async fn acting_maintainers(
    connection: &mut sqlx::SqliteConnection,
    project_id: &str,
) -> sqlx::Result<Vec<String>> {
    let maintainers: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT u.id, u.role, u.kind FROM project_members pm JOIN users u ON u.id = pm.user_id \
         WHERE pm.project_id = ?1 AND pm.role = 'maintainer' AND u.status IN ('active', 'invited')",
    )
    .bind(project_id)
    .fetch_all(connection)
    .await?;
    let acting = maintainers.into_iter().filter(|(_, instance_role, kind)| {
        let source = if kind == "service" {
            AuthSource::ApiToken
        } else {
            AuthSource::Session
        };
        matches!(instance_role.as_str(), "owner" | "admin")
            || effective_member_role(ProjectRole::Maintainer, instance_role, &source)
                == ProjectRole::Maintainer
    });
    Ok(acting.map(|(id, ..)| id).collect())
}

/// The apps `user_id` is a maintainer of that have no maintainer who can act.
/// Asked after an account is disabled: the owner and admins still manage
/// those apps, and nobody else does until one of them names a maintainer.
pub(crate) async fn apps_without_a_maintainer(
    connection: &mut sqlx::SqliteConnection,
    user_id: &str,
) -> sqlx::Result<Vec<String>> {
    let maintained: Vec<String> = sqlx::query_scalar(
        "SELECT project_id FROM project_members WHERE user_id = ?1 AND role = 'maintainer' \
         ORDER BY project_id",
    )
    .bind(user_id)
    .fetch_all(&mut *connection)
    .await?;
    let mut left = Vec::new();
    for project_id in maintained {
        if acting_maintainers(connection, &project_id)
            .await?
            .is_empty()
        {
            left.push(project_id);
        }
    }
    Ok(left)
}

/// `PATCH /v1/projects/{project_id}/members/{user_id}` — update a member's role.
pub async fn update_project_member(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    AxumPath((project_id, user_id)): AxumPath<(String, String)>,
    Json(req): Json<UpdateProjectMemberRequest>,
) -> ApiResult<UpdateProjectMemberResponse> {
    let pool = state.db.clone();

    crate::project_rbac::require_project_access(
        &pool,
        &auth.0,
        &project_id,
        ProjectPermission::ManageMembers,
    )
    .await?;

    let target_instance_role: Option<String> =
        sqlx::query_scalar("SELECT role FROM users WHERE id = ?1")
            .bind(&user_id)
            .fetch_optional(&pool)
            .await
            .map_err(map_store_error("Failed to check target user role"))?;
    if target_instance_role.as_deref() == Some("qa_viewer") && req.role != ProjectRole::Viewer {
        return Err(bad_request(
            "invalid_project_role",
            "QA Viewer users can only be assigned the Viewer project role",
        ));
    }

    let now = now_unix();
    // Taken before counting, so two maintainers cannot be demoted at once.
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(map_store_error("Failed to update project member"))?;

    // Prevent demoting the last maintainer — would leave project unmanageable
    if req.role != ProjectRole::Maintainer
        && is_last_maintainer(&mut tx, &project_id, &user_id)
            .await
            .map_err(map_store_error("Failed to count the maintainers"))?
    {
        return Err(conflict(
            "last_maintainer",
            "Cannot demote the last maintainer — project would become unmanageable",
        ));
    }

    let result = sqlx::query(
        "UPDATE project_members SET role = ?1, updated_at = ?2 WHERE project_id = ?3 AND user_id = ?4",
    )
    .bind(req.role.to_string())
    .bind(now)
    .bind(&project_id)
    .bind(&user_id)
    .execute(&mut *tx)
    .await
    .map_err(map_store_error("Failed to update project member"))?;

    if result.rows_affected() == 0 {
        return Err(not_found("not_found", "Project member not found"));
    }
    // Viewers cannot approve promotions, so a demoted member stops being a
    // named approver.
    if req.role == ProjectRole::Viewer {
        forget_approver(&mut tx, &project_id, &user_id)
            .await
            .map_err(map_store_error("Failed to update project member"))?;
    }
    tx.commit()
        .await
        .map_err(map_store_error("Failed to update project member"))?;

    let details = serde_json::json!({
        "target_user_id": user_id,
        "new_role": req.role.to_string(),
        "updated_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "project_member_role_updated",
        "project",
        Some(&project_id),
        Some(&details),
    )
    .await;

    info!(project_id = %project_id, user_id = %user_id, role = %req.role, "project member role updated");

    let row = sqlx::query(
        "SELECT pm.id, pm.project_id, pm.user_id, pm.role, pm.created_at, pm.updated_at, \
                u.email AS user_email, u.role AS user_role, \
                u.display_name AS user_display_name, u.avatar_url AS user_avatar_url \
         FROM project_members pm \
         JOIN users u ON u.id = pm.user_id \
         WHERE pm.project_id = ?1 AND pm.user_id = ?2",
    )
    .bind(&project_id)
    .bind(&user_id)
    .fetch_one(&pool)
    .await
    .map_err(map_store_error("Failed to fetch updated member"))?;

    let member = row_to_project_member(&row)
        .map_err(|_| internal_err("data_error", "Invalid project role in database"))?;

    Ok(Json(UpdateProjectMemberResponse { member }))
}

/// `DELETE /v1/projects/{project_id}/members/{user_id}` — remove a member from a project.
pub async fn remove_project_member(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    AxumPath((project_id, user_id)): AxumPath<(String, String)>,
) -> ApiResult<RemoveProjectMemberResponse> {
    let pool = state.db.clone();

    crate::project_rbac::require_project_access(
        &pool,
        &auth.0,
        &project_id,
        ProjectPermission::ManageMembers,
    )
    .await?;

    let remove_failed = |e: sqlx::Error| {
        error!(error = %e, "failed to remove project member");
        internal_err("store_error", "Failed to remove project member")
    };
    // Taken before counting, so two maintainers cannot be removed at once.
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(remove_failed)?;

    // Prevent removing the last maintainer — would leave project unmanageable
    if is_last_maintainer(&mut tx, &project_id, &user_id)
        .await
        .map_err(map_store_error("Failed to count the maintainers"))?
    {
        return Err(conflict(
            "last_maintainer",
            "Cannot remove the last maintainer — project would become unmanageable",
        ));
    }

    let result = sqlx::query("DELETE FROM project_members WHERE project_id = ?1 AND user_id = ?2")
        .bind(&project_id)
        .bind(&user_id)
        .execute(&mut *tx)
        .await
        .map_err(remove_failed)?;

    if result.rows_affected() == 0 {
        return Err(not_found("not_found", "Project member not found"));
    }
    // A former member no longer approves promotions here.
    forget_approver(&mut tx, &project_id, &user_id)
        .await
        .map_err(remove_failed)?;
    tx.commit().await.map_err(remove_failed)?;

    let details = serde_json::json!({
        "removed_user_id": user_id,
        "removed_by": auth.0.email,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "project_member_removed",
        "project",
        Some(&project_id),
        Some(&details),
    )
    .await;

    info!(project_id = %project_id, user_id = %user_id, "project member removed");

    Ok(Json(RemoveProjectMemberResponse { ok: true }))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    /// The app everything happens in; `p2` is the app next to it.
    const MEMBERS: &str = "/v1/projects/p1/members";
    const CANDIDATES: &str = "/v1/projects/p1/members/candidates";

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

        async fn api_token(&self, session: &str, body: Value) -> String {
            let (status, created) = self.send("POST", session, "/v1/api-tokens", body).await;
            assert_eq!(status, 200, "{created}");
            created["token"].as_str().unwrap().to_string()
        }

        /// Every membership of both apps, as `app/user/role`.
        async fn members(&self) -> Vec<String> {
            sqlx::query_scalar(
                "SELECT project_id || '/' || user_id || '/' || role FROM project_members \
                 ORDER BY project_id, user_id",
            )
            .fetch_all(&self.pool)
            .await
            .unwrap()
        }

        /// The named approvers of an app's only track, as its API lists them.
        async fn approvers(&self, session: &str, project_id: &str) -> Vec<String> {
            let path = format!("/v1/projects/{project_id}/environments");
            let (status, list) = self.get(session, &path).await;
            assert_eq!(status, 200, "{list}");
            list["environments"][0]["approvers"]["users"]
                .as_array()
                .unwrap_or_else(|| panic!("{list}"))
                .iter()
                .map(|user| user["user_id"].as_str().unwrap().to_string())
                .collect()
        }
    }

    async fn daemon() -> Daemon {
        let inner = crate::store::test_db::TestDaemon::start_with_setup(
            &[
                "INSERT INTO users (id, email, oidc_subject, role, status, created_at, updated_at) \
                 VALUES ('own', 'own@example.com', 'own', 'owner', 'active', 0, 0), \
                        ('adm', 'adm@example.com', 'adm', 'admin', 'active', 0, 0), \
                        ('mai', 'mai@example.com', 'mai', 'developer', 'active', 0, 0), \
                        ('dev', 'dev@example.com', 'dev', 'developer', 'active', 0, 0), \
                        ('vie', 'vie@example.com', 'vie', 'developer', 'active', 0, 0), \
                        ('out', 'out@example.com', 'out', 'developer', 'active', 0, 0), \
                        ('tst', 'tst@example.com', 'tst', 'qa_viewer', 'active', 0, 0), \
                        ('inv', 'inv@example.com', 'inv', 'developer', 'invited', 0, 0), \
                        ('off', 'off@example.com', 'off', 'developer', 'disabled', 0, 0)",
                "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
                 VALUES ('p1', 'Kite', 'own', 0, 0), ('p2', 'Coin', 'own', 0, 0)",
                "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
                 VALUES ('m1', 'p1', 'mai', 'maintainer', 'own', 0, 0), \
                        ('m2', 'p1', 'dev', 'developer', 'own', 0, 0), \
                        ('m3', 'p1', 'vie', 'viewer', 'own', 0, 0), \
                        ('m4', 'p2', 'out', 'maintainer', 'own', 0, 0), \
                        ('m5', 'p2', 'dev', 'developer', 'own', 0, 0)",
            ],
            Some(None),
        )
        .await;
        Daemon(inner)
    }

    #[tokio::test]
    async fn only_an_apps_maintainers_and_admins_manage_its_members() {
        let d = daemon().await;
        // Older data can hold a tester with a higher app role.
        sqlx::query(
            "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
             VALUES ('m6', 'p1', 'tst', 'maintainer', 'own', 0, 0)",
        )
        .execute(&d.pool)
        .await
        .unwrap();
        let owner = d.session("own").await;
        let maintainer = d.session("mai").await;
        let manage = json!(["read", "manage"]);
        let refused = [
            ("a developer", d.session("dev").await, 403),
            ("a viewer", d.session("vie").await, 403),
            ("a tester", d.session("tst").await, 403),
            ("another app's maintainer", d.session("out").await, 404),
            (
                "an owner's token without the ability",
                d.api_token(
                    &owner,
                    json!({"name": "a", "role": "owner", "abilities": ["read", "build", "release_manage"]}),
                )
                .await,
                403,
            ),
            (
                "an owner's token for another app",
                d.api_token(
                    &owner,
                    json!({"name": "b", "role": "owner", "abilities": manage, "project_ids": ["p2"]}),
                )
                .await,
                404,
            ),
            (
                "a maintainer's token, a developer at most",
                d.api_token(
                    &maintainer,
                    json!({"name": "c", "role": "developer", "abilities": manage}),
                )
                .await,
                403,
            ),
        ];
        let before = d.members().await;
        let calls = [
            ("GET", CANDIDATES.to_string(), Value::Null),
            (
                "POST",
                MEMBERS.to_string(),
                json!({"user_id": "inv", "role": "viewer"}),
            ),
            (
                "PATCH",
                format!("{MEMBERS}/vie"),
                json!({"role": "developer"}),
            ),
            ("DELETE", format!("{MEMBERS}/vie"), Value::Null),
        ];
        for (who, token, expected) in &refused {
            for (method, path, body) in &calls {
                let (status, answer) = d.send(method, token, path, body.clone()).await;
                assert_eq!(status, *expected, "{who}: {method} {path}: {answer}");
                let code = if *expected == 404 {
                    "not_found"
                } else {
                    "permission_denied"
                };
                assert_eq!(answer["code"], code, "{who}: {method} {path}");
            }
        }
        assert_eq!(d.members().await, before);

        let app_token = d
            .api_token(
                &owner,
                json!({"name": "d", "role": "owner", "abilities": manage, "project_ids": ["p1"]}),
            )
            .await;
        for (who, token) in [
            ("the maintainer", maintainer),
            ("an admin", d.session("adm").await),
            ("the owner", owner),
            ("an owner's token for this app", app_token),
        ] {
            for (method, path, body) in &calls {
                let (status, answer) = d.send(method, &token, path, body.clone()).await;
                let expected = if *method == "POST" { 201 } else { 200 };
                assert_eq!(status, expected, "{who}: {method} {path}: {answer}");
            }
            // Back to the start for the next one.
            for (method, path, body) in [
                ("DELETE", format!("{MEMBERS}/inv"), Value::Null),
                (
                    "POST",
                    MEMBERS.to_string(),
                    json!({"user_id": "vie", "role": "viewer"}),
                ),
            ] {
                let (status, answer) = d.send(method, &token, &path, body).await;
                assert!(status < 300, "{who}: {method} {path}: {answer}");
            }
            assert_eq!(d.members().await, before, "{who}");
        }
    }

    #[tokio::test]
    async fn only_people_who_need_access_can_be_added_and_only_once() {
        let d = daemon().await;
        let maintainer = d.session("mai").await;
        let before = d.members().await;

        let candidates = async || {
            let (status, list) = d.get(&maintainer, CANDIDATES).await;
            assert_eq!(status, 200, "{list}");
            list["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|user| user["id"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        // Not the owner, an admin, a disabled user or a member of this app.
        // Being in another app does not matter.
        assert_eq!(candidates().await, ["inv", "out", "tst"]);

        for (user_id, status, code) in [
            ("own", 400, "invalid_user"),
            ("adm", 400, "invalid_user"),
            ("off", 400, "invalid_user"),
            ("nobody", 400, "invalid_user"),
            ("vie", 409, "already_member"),
        ] {
            let body = json!({"user_id": user_id, "role": "developer"});
            let (got, answer) = d.send("POST", &maintainer, MEMBERS, body).await;
            assert_eq!((got, &answer["code"]), (status, &json!(code)), "{user_id}");
        }
        assert_eq!(d.members().await, before);

        let body = json!({"user_id": "inv", "role": "developer"});
        let (status, added) = d.send("POST", &maintainer, MEMBERS, body).await;
        assert_eq!(status, 201, "{added}");
        assert_eq!(added["member"]["user_email"], "inv@example.com");
        assert_eq!(added["member"]["role"], "developer");
        assert!(d.members().await.contains(&"p1/inv/developer".to_string()));
        assert_eq!(candidates().await, ["out", "tst"]);

        // An admin reaches every app, so an app that is not there needs its
        // own answer.
        let admin = d.session("adm").await;
        let body = json!({"user_id": "inv", "role": "developer"});
        let (status, _) = d
            .send("POST", &admin, "/v1/projects/gone/members", body)
            .await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn a_tester_can_only_be_a_viewer() {
        let d = daemon().await;
        let owner = d.session("own").await;
        for role in ["developer", "maintainer"] {
            let body = json!({"user_id": "tst", "role": role});
            let (status, answer) = d.send("POST", &owner, MEMBERS, body).await;
            assert_eq!(status, 400, "{answer}");
            assert_eq!(answer["code"], "invalid_project_role");
        }
        let body = json!({"user_id": "tst", "role": "viewer"});
        assert_eq!(d.send("POST", &owner, MEMBERS, body).await.0, 201);
        let with_viewer = d.members().await;
        for role in ["developer", "maintainer"] {
            let (status, answer) = d
                .send(
                    "PATCH",
                    &owner,
                    &format!("{MEMBERS}/tst"),
                    json!({"role": role}),
                )
                .await;
            assert_eq!(status, 400, "{answer}");
            assert_eq!(answer["code"], "invalid_project_role");
        }
        assert_eq!(d.members().await, with_viewer);
    }

    #[tokio::test]
    async fn an_app_keeps_its_last_maintainer() {
        let d = daemon().await;
        // Not even the owner, and another app's maintainer does not count.
        let owner = d.session("own").await;
        let mai = format!("{MEMBERS}/mai");
        let before = d.members().await;
        for (method, body) in [
            ("PATCH", json!({"role": "developer"})),
            ("PATCH", json!({"role": "viewer"})),
            ("DELETE", Value::Null),
        ] {
            let (status, answer) = d.send(method, &owner, &mai, body).await;
            assert_eq!(status, 409, "{method}: {answer}");
            assert_eq!(answer["code"], "last_maintainer");
        }
        assert_eq!(d.members().await, before);

        // With a second maintainer the first can step down, and then the
        // second is the last.
        let dev = format!("{MEMBERS}/dev");
        let maintainer = json!({"role": "maintainer"});
        assert_eq!(d.send("PATCH", &owner, &dev, maintainer).await.0, 200);
        let developer = json!({"role": "developer"});
        let (status, changed) = d.send("PATCH", &owner, &mai, developer).await;
        assert_eq!(status, 200, "{changed}");
        assert_eq!(changed["member"]["role"], "developer");
        assert_eq!(d.send("DELETE", &owner, &dev, Value::Null).await.0, 409);

        // Anyone else can still be removed.
        assert_eq!(d.send("DELETE", &owner, &mai, Value::Null).await.0, 200);
        assert_eq!(
            d.members().await,
            [
                "p1/dev/maintainer",
                "p1/vie/viewer",
                "p2/dev/developer",
                "p2/out/maintainer"
            ]
        );
    }

    #[tokio::test]
    async fn a_maintainer_who_cannot_act_does_not_count_as_one() {
        for (who, statement, stands_in) in [
            // Older data can hold a tester with a higher app role.
            (
                "a tester",
                "UPDATE users SET role = 'qa_viewer' WHERE id = 'dev'",
                false,
            ),
            (
                "a disabled person",
                "UPDATE users SET status = 'disabled' WHERE id = 'dev'",
                false,
            ),
            // It signs in with API tokens only, which never manage members.
            (
                "a service account",
                "UPDATE users SET kind = 'service' WHERE id = 'dev'",
                false,
            ),
            (
                "an invited person",
                "UPDATE users SET status = 'invited' WHERE id = 'dev'",
                true,
            ),
            (
                "someone now an admin",
                "UPDATE users SET role = 'admin' WHERE id = 'dev'",
                true,
            ),
        ] {
            for (method, body) in [
                ("PATCH", json!({"role": "developer"})),
                ("DELETE", Value::Null),
            ] {
                let d = daemon().await;
                for statement in [
                    "UPDATE project_members SET role = 'maintainer' WHERE id = 'm2'",
                    statement,
                ] {
                    sqlx::query(statement).execute(&d.pool).await.unwrap();
                }
                let owner = d.session("own").await;
                let before = d.members().await;
                let mai = format!("{MEMBERS}/mai");
                let (status, answer) = d.send(method, &owner, &mai, body.clone()).await;
                if stands_in {
                    assert_eq!(status, 200, "{method} beside {who}: {answer}");
                    continue;
                }
                assert_eq!(status, 409, "{method} beside {who}: {answer}");
                assert_eq!(answer["code"], "last_maintainer");
                assert_eq!(d.members().await, before);

                // The one who cannot act can go: the app keeps its maintainer.
                let dev = format!("{MEMBERS}/dev");
                let viewer = json!({"role": "viewer"});
                assert_eq!(d.send("PATCH", &owner, &dev, viewer).await.0, 200, "{who}");
                assert_eq!(
                    d.send("DELETE", &owner, &dev, Value::Null).await.0,
                    200,
                    "{who}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_demoted_or_removed_member_is_no_longer_a_named_approver() {
        let d = daemon().await;
        for statement in [
            "INSERT INTO project_environments (id, project_id, env_key, name, store, track, approval_required, created_at, updated_at) \
             VALUES ('e1', 'p1', 'production', 'Production', 'google_play', 'production', 1, 0, 0), \
                    ('e2', 'p2', 'production', 'Production', 'google_play', 'production', 1, 0, 0)",
            "INSERT INTO environment_approvers (environment_id, user_id, created_at) \
             VALUES ('e1', 'mai', 0), ('e1', 'dev', 1), ('e2', 'dev', 0)",
        ] {
            sqlx::query(statement).execute(&d.pool).await.unwrap();
        }
        let owner = d.session("own").await;
        let dev = format!("{MEMBERS}/dev");
        assert_eq!(d.approvers(&owner, "p1").await, ["dev", "mai"]);

        // A maintainer who becomes a developer may still approve.
        for role in ["maintainer", "developer"] {
            assert_eq!(
                d.send("PATCH", &owner, &dev, json!({"role": role})).await.0,
                200
            );
        }
        assert_eq!(d.approvers(&owner, "p1").await, ["dev", "mai"]);

        // Coming back as a developer does not bring the approval right back.
        for role in ["viewer", "developer"] {
            assert_eq!(
                d.send("PATCH", &owner, &dev, json!({"role": role})).await.0,
                200
            );
        }
        assert_eq!(d.approvers(&owner, "p1").await, ["mai"]);

        // The same after leaving the app.
        sqlx::query("INSERT INTO environment_approvers VALUES ('e1', 'dev', 1)")
            .execute(&d.pool)
            .await
            .unwrap();
        assert_eq!(d.send("DELETE", &owner, &dev, Value::Null).await.0, 200);
        let body = json!({"user_id": "dev", "role": "developer"});
        assert_eq!(d.send("POST", &owner, MEMBERS, body).await.0, 201);
        assert_eq!(d.approvers(&owner, "p1").await, ["mai"]);

        // Their part in another app is untouched.
        assert_eq!(d.approvers(&owner, "p2").await, ["dev"]);
    }

    #[tokio::test]
    async fn a_removed_member_loses_only_that_app_and_at_once() {
        let d = daemon().await;
        for statement in [
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'Release', 0, 0), ('pl2', 'p2', 'Release', 0, 0)",
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, queued_at, created_at, updated_at) \
             VALUES ('b1', 'p1', 'pl1', 1, 'failed', 'manual', 0, 0, 0), \
                    ('b2', 'p2', 'pl2', 1, 'failed', 'manual', 0, 0, 0)",
        ] {
            sqlx::query(statement).execute(&d.pool).await.unwrap();
        }
        // Signed in before the removal, and an API token of theirs.
        let session = d.session("dev").await;
        let token = d
            .api_token(&session, json!({"name": "ci", "role": "developer"}))
            .await;
        let owned = [
            "/v1/projects/p1",
            "/v1/projects/p1/members",
            "/v1/builds/b1",
            "/v1/pipelines/pl1",
        ];
        for credential in [&session, &token] {
            for path in owned {
                assert_eq!(d.get(credential, path).await.0, 200, "{path}");
            }
        }

        let maintainer = d.session("mai").await;
        let dev = format!("{MEMBERS}/dev");
        let (status, answer) = d.send("DELETE", &maintainer, &dev, Value::Null).await;
        assert_eq!(status, 200, "{answer}");

        for credential in [&session, &token] {
            for path in owned {
                assert_eq!(d.get(credential, path).await.0, 404, "{path}");
            }
            let (_, projects) = d.get(credential, "/v1/projects").await;
            assert_eq!(projects["total"], 1, "{projects}");
            assert_eq!(projects["projects"][0]["id"], "p2");
            let (_, builds) = d.get(credential, "/v1/builds").await;
            assert_eq!(builds["total"], 1, "{builds}");
            assert_eq!(builds["builds"][0]["id"], "b2");
        }

        // There is no one left to remove or change.
        assert_eq!(
            d.send("DELETE", &maintainer, &dev, Value::Null).await.0,
            404
        );
        let viewer = json!({"role": "viewer"});
        assert_eq!(d.send("PATCH", &maintainer, &dev, viewer).await.0, 404);
    }
}
