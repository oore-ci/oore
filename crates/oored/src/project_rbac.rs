use oore_contract::ProjectRole;

use crate::session::{
    Ability, AbilityCheck, AuthSource, GateCheck, current_ability_check, current_allows_project,
    current_gate, last_project, note_project, record_gated, record_refusal,
};
use crate::util::{ApiFailure, forbidden, map_store_error, not_found};

/// Keeps a query to the apps the caller can see: those `member_user_id`
/// belongs to (`None` for owners and admins), within the token's own limit.
/// `project_column` names the query's project id.
pub(crate) fn push_visible_projects(
    query: &mut sqlx::QueryBuilder<sqlx::Sqlite>,
    project_column: &str,
    member_user_id: Option<&str>,
) {
    if let Some(user_id) = member_user_id {
        query
            .push(" AND EXISTS (SELECT 1 FROM project_members pm WHERE pm.project_id = ")
            .push(project_column)
            .push(" AND pm.user_id = ")
            .push_bind(user_id.to_string())
            .push(")");
    }
    if let Some(limit) = crate::session::current_project_limit_sql(project_column) {
        query.push(" AND ").push(limit);
    }
}

/// The resolved permission level a user has on a specific project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EffectiveProjectRole {
    /// Instance owner or admin — implicit full access to every project.
    InstanceAdmin,
    /// Explicit membership in the project.
    Member(ProjectRole),
    /// No access.
    None,
}

impl EffectiveProjectRole {
    fn level(&self) -> u8 {
        match self {
            Self::None => 0,
            Self::Member(ProjectRole::Viewer) => 1,
            Self::Member(ProjectRole::Developer) => 2,
            Self::Member(ProjectRole::Maintainer) => 3,
            Self::InstanceAdmin => 4,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectPermission {
    Read,
    Write,
    Delete,
    ManageMembers,
    ManagePipelines,
    TriggerBuild,
    CancelBuild,
    ReadArtifacts,
    WriteArtifacts,
    DeleteArtifacts,
    /// Pause or halt a store release.
    OperateRelease,
    /// Create, raise, resume, complete or approve a store release.
    ManageReleases,
    /// Approve or reject a gated build, and change a pipeline's approval policy.
    ApproveBuild,
}

impl ProjectPermission {
    pub const ALL: [Self; 13] = [
        Self::Read,
        Self::Write,
        Self::Delete,
        Self::ManageMembers,
        Self::ManagePipelines,
        Self::TriggerBuild,
        Self::CancelBuild,
        Self::ReadArtifacts,
        Self::WriteArtifacts,
        Self::DeleteArtifacts,
        Self::OperateRelease,
        Self::ManageReleases,
        Self::ApproveBuild,
    ];

    /// A stable name, kept on approval requests.
    pub fn name(self) -> String {
        format!("{self:?}")
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.name() == name)
    }

    /// The token ability this permission needs.
    pub fn ability(self) -> Ability {
        match self {
            Self::Read | Self::ReadArtifacts => Ability::Read,
            Self::TriggerBuild | Self::CancelBuild | Self::WriteArtifacts => Ability::Build,
            Self::OperateRelease => Ability::ReleaseOperate,
            Self::ManageReleases | Self::ApproveBuild => Ability::ReleaseManage,
            Self::Write
            | Self::Delete
            | Self::ManageMembers
            | Self::ManagePipelines
            | Self::DeleteArtifacts => Ability::Manage,
        }
    }
}

/// Apply instance-role limits to an existing project membership.
/// Owner/admin bypass belongs to callers; this also serves project-list responses.
pub(crate) fn effective_member_role(
    stored_role: ProjectRole,
    instance_role: &str,
    auth_source: &AuthSource,
) -> ProjectRole {
    if instance_role == "qa_viewer" {
        return ProjectRole::Viewer;
    }
    if *auth_source == AuthSource::ApiToken {
        return match (instance_role, stored_role) {
            ("developer", ProjectRole::Maintainer | ProjectRole::Developer) => {
                ProjectRole::Developer
            }
            _ => ProjectRole::Viewer,
        };
    }
    stored_role
}

/// Resolve the effective project role for a user on a given project.
///
/// Rules:
/// 1. Instance `owner` / `admin` → `InstanceAdmin` (bypass membership).
/// 2. Explicit `project_members` row → `Member(role)`.
/// 3. Otherwise → `None`.
///
/// QA sessions are always capped at Viewer. API tokens are capped at the
/// maximum implied by the token's instance role. This prevents a stale or
/// accidentally elevated membership from bypassing the instance-level role.
pub async fn resolve_effective_project_role(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    instance_role: &str,
    project_id: &str,
    auth_source: &AuthSource,
) -> Result<EffectiveProjectRole, ApiFailure> {
    // An API token limited to chosen apps sees nothing of the others.
    if !current_allows_project(project_id) {
        return Ok(EffectiveProjectRole::None);
    }
    note_project(project_id);
    // An approved call may do only what both its token and the person who
    // approved it could do on this app.
    let gate = current_gate();
    if *auth_source == AuthSource::ApiToken
        && let Some(approver) = gate.as_ref().and_then(|gate| gate.approver())
    {
        let token =
            stored_project_role(pool, user_id, &approver.token_role, project_id, auth_source)
                .await?;
        let person = stored_project_role(
            pool,
            &approver.user_id,
            &approver.role,
            project_id,
            &AuthSource::Session,
        )
        .await?;
        return Ok(if person.level() < token.level() {
            person
        } else {
            token
        });
    }
    stored_project_role(pool, user_id, instance_role, project_id, auth_source).await
}

async fn stored_project_role(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    instance_role: &str,
    project_id: &str,
    auth_source: &AuthSource,
) -> Result<EffectiveProjectRole, ApiFailure> {
    project_role(pool, user_id, instance_role, project_id, auth_source)
        .await
        .map_err(map_store_error("Failed to check project membership"))
}

/// A person's role on a project as their own signed-in session would have
/// it, for work outside a request such as choosing who to notify.
pub(crate) async fn person_project_role(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    instance_role: &str,
    project_id: &str,
) -> sqlx::Result<EffectiveProjectRole> {
    project_role(
        pool,
        user_id,
        instance_role,
        project_id,
        &AuthSource::Session,
    )
    .await
}

async fn project_role(
    pool: &sqlx::SqlitePool,
    user_id: &str,
    instance_role: &str,
    project_id: &str,
    auth_source: &AuthSource,
) -> sqlx::Result<EffectiveProjectRole> {
    if instance_role == "owner" || instance_role == "admin" {
        return Ok(EffectiveProjectRole::InstanceAdmin);
    }
    let role: Option<String> = sqlx::query_scalar(
        "SELECT role FROM project_members WHERE project_id = ?1 AND user_id = ?2",
    )
    .bind(project_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    Ok(role
        .and_then(|role| role.parse::<ProjectRole>().ok())
        .map_or(EffectiveProjectRole::None, |role| {
            EffectiveProjectRole::Member(effective_member_role(role, instance_role, auth_source))
        }))
}

/// Check whether the effective project role grants the requested permission.
pub fn check_project_permission(
    effective_role: &EffectiveProjectRole,
    permission: ProjectPermission,
) -> bool {
    if !role_allows(effective_role, permission) {
        record_refusal(None);
        return false;
    }
    // An API token also needs the ability behind the permission.
    let ability = permission.ability();
    match current_ability_check(ability) {
        AbilityCheck::Allowed => true,
        AbilityCheck::Denied => {
            record_refusal(Some(ability));
            false
        }
        AbilityCheck::Gated => {
            record_gated(
                ability,
                GateCheck::Project {
                    project_id: last_project(),
                    permission: permission.name(),
                },
            );
            false
        }
    }
}

/// The role check alone, without the request's token.
pub fn role_allows(effective_role: &EffectiveProjectRole, permission: ProjectPermission) -> bool {
    match effective_role {
        EffectiveProjectRole::InstanceAdmin => true,
        EffectiveProjectRole::Member(role) => role_has_permission(role, permission),
        EffectiveProjectRole::None => false,
    }
}

fn role_has_permission(role: &ProjectRole, perm: ProjectPermission) -> bool {
    match role {
        ProjectRole::Maintainer => true,
        ProjectRole::Developer => matches!(
            perm,
            ProjectPermission::Read
                | ProjectPermission::ManagePipelines
                | ProjectPermission::TriggerBuild
                | ProjectPermission::CancelBuild
                | ProjectPermission::ReadArtifacts
                | ProjectPermission::WriteArtifacts
                | ProjectPermission::OperateRelease
        ),
        ProjectRole::Viewer => matches!(
            perm,
            ProjectPermission::Read | ProjectPermission::ReadArtifacts
        ),
    }
}

/// The answer for a build whose project the caller cannot see: the same as
/// for a build that does not exist.
pub fn hide_build(error: ApiFailure) -> ApiFailure {
    if error.0 == axum::http::StatusCode::NOT_FOUND {
        not_found("not_found", "Build not found")
    } else {
        error
    }
}

/// Require a specific project permission, returning 404 if the user has no
/// access at all (to avoid leaking project existence) or 403 if they have
/// access but lack the specific permission.
pub fn require_project_permission(
    effective_role: &EffectiveProjectRole,
    permission: ProjectPermission,
) -> Result<(), ApiFailure> {
    if *effective_role == EffectiveProjectRole::None {
        return Err(not_found("not_found", "Project not found"));
    }
    if check_project_permission(effective_role, permission) {
        Ok(())
    } else {
        Err(forbidden(
            "permission_denied",
            "You do not have permission to perform this action on this project",
        ))
    }
}

pub(crate) async fn require_project_exists<'e>(
    db: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    project_id: &str,
) -> Result<(), ApiFailure> {
    let exists: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM projects WHERE id = ?1)")
        .bind(project_id)
        .fetch_one(db)
        .await
        .map_err(map_store_error("Failed to load the project"))?;
    if !exists {
        return Err(not_found("not_found", "Project not found"));
    }
    Ok(())
}

/// Resolve the caller's effective project role and require `permission` in one call.
pub async fn require_project_access(
    pool: &sqlx::SqlitePool,
    session: &crate::session::SessionInfo,
    project_id: &str,
    permission: ProjectPermission,
) -> Result<EffectiveProjectRole, crate::util::ApiFailure> {
    let effective = resolve_effective_project_role(
        pool,
        &session.user_id,
        &session.role,
        project_id,
        &session.auth_source,
    )
    .await?;
    require_project_permission(&effective, permission)?;
    Ok(effective)
}

/// Resolve project membership for a direct pipeline-id route and require the
/// requested project permission. Returns the pipeline's project id.
pub async fn require_pipeline_project_permission(
    pool: &sqlx::SqlitePool,
    session: &crate::session::SessionInfo,
    pipeline_id: &str,
    permission: ProjectPermission,
) -> Result<String, ApiFailure> {
    let project_id: String = sqlx::query_scalar("SELECT project_id FROM pipelines WHERE id = ?1")
        .bind(pipeline_id)
        .fetch_optional(pool)
        .await
        .map_err(map_store_error("Failed to check pipeline access"))?
        .ok_or_else(|| not_found("not_found", "Pipeline not found"))?;

    // To someone outside the app, the same as a pipeline that does not exist.
    require_project_access(pool, session, &project_id, permission)
        .await
        .map_err(|error| {
            if error.0 == axum::http::StatusCode::NOT_FOUND {
                not_found("not_found", "Pipeline not found")
            } else {
                error
            }
        })?;
    Ok(project_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn membership_limits_match_project_responses_and_authorization() {
        use AuthSource::{ApiToken, Session};
        use ProjectRole::{Developer, Maintainer, Viewer};

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE project_members (project_id TEXT, user_id TEXT, role TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO project_members VALUES ('project', 'member', 'viewer')")
            .execute(&pool)
            .await
            .unwrap();

        for (instance_role, source, expected) in [
            ("developer", Session, [Maintainer, Developer, Viewer]),
            ("developer", ApiToken, [Developer, Developer, Viewer]),
            ("qa_viewer", Session, [Viewer, Viewer, Viewer]),
            ("qa_viewer", ApiToken, [Viewer, Viewer, Viewer]),
            ("unknown", Session, [Maintainer, Developer, Viewer]),
            ("unknown", ApiToken, [Viewer, Viewer, Viewer]),
        ] {
            for (stored, expected) in [Maintainer, Developer, Viewer].into_iter().zip(expected) {
                sqlx::query("UPDATE project_members SET role = ?1")
                    .bind(stored.to_string())
                    .execute(&pool)
                    .await
                    .unwrap();
                assert_eq!(
                    effective_member_role(stored, instance_role, &source),
                    expected
                );
                assert_eq!(
                    resolve_effective_project_role(
                        &pool,
                        "member",
                        instance_role,
                        "project",
                        &source
                    )
                    .await
                    .unwrap(),
                    EffectiveProjectRole::Member(expected)
                );
            }
            assert_eq!(
                resolve_effective_project_role(
                    &pool,
                    "non-member",
                    instance_role,
                    "project",
                    &source
                )
                .await
                .unwrap(),
                EffectiveProjectRole::None
            );
        }
        for instance_role in ["owner", "admin"] {
            for source in [Session, ApiToken] {
                assert_eq!(
                    resolve_effective_project_role(
                        &pool,
                        "non-member",
                        instance_role,
                        "project",
                        &source
                    )
                    .await
                    .unwrap(),
                    EffectiveProjectRole::InstanceAdmin
                );
            }
        }
    }
}
