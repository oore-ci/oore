use crate::util::{ApiFailure, forbidden};
use std::collections::HashSet;

use crate::session::{
    Ability, AbilityCheck, GateCheck, current_ability_check, record_gated, record_refusal,
};

/// The token ability an instance-level action needs.
pub fn ability_for(action: &str) -> Ability {
    if action == "read" {
        Ability::Read
    } else {
        Ability::Manage
    }
}

/// Instance resources that a token limited to chosen apps may still change:
/// tokens, which inherit its limit, and pipelines, which check their app.
const WITHIN_AN_APP: [&str; 2] = ["api_tokens", "pipelines"];

/// Whether the request's token is limited to chosen apps while the action
/// changes something that belongs to the whole instance. A runner, a setting
/// or a person reaches every app, so such a token may only read them.
pub fn beyond_app_limit(resource: &str, action: &str) -> bool {
    action != "read"
        && !WITHIN_AN_APP.contains(&resource)
        && crate::session::current_project_limit().is_some()
}

pub fn limited_to_apps() -> ApiFailure {
    forbidden(
        "token_limited_to_apps",
        "This token is limited to chosen apps, so it cannot change what belongs to the whole instance",
    )
}

const POLICY: &str = include_str!("../rbac_policy.csv");

/// The `(role, resource, action)` rows the policy allows.
type Policy = HashSet<(&'static str, &'static str, &'static str)>;

fn parse_policy(csv: &'static str) -> anyhow::Result<Policy> {
    let mut allows = HashSet::new();
    for (index, raw_line) in csv.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&'static str> = line.split(',').map(str::trim).collect();
        let ["p", role, resource, action] = parts.as_slice() else {
            anyhow::bail!("invalid RBAC policy line {}: {raw_line}", index + 1);
        };
        allows.insert((*role, *resource, *action));
    }
    Ok(allows)
}

/// Static RBAC policy enforcer backed by `rbac_policy.csv`.
pub struct CasbinEnforcer {
    policy: Policy,
}

impl CasbinEnforcer {
    /// Check whether `role` is allowed to perform `action` on `resource`.
    ///
    /// Inside a request signed in with an API token, the token must also hold
    /// the ability the pair needs (see `ability_for`).
    pub async fn check(&self, role: &str, resource: &str, action: &str) -> bool {
        if !self.role_allows(role, resource, action) || beyond_app_limit(resource, action) {
            record_refusal(None);
            return false;
        }
        let ability = ability_for(action);
        match current_ability_check(ability) {
            AbilityCheck::Allowed => true,
            AbilityCheck::Denied => {
                record_refusal(Some(ability));
                false
            }
            AbilityCheck::Gated => {
                record_gated(
                    ability,
                    GateCheck::Instance {
                        resource: resource.to_string(),
                        action: action.to_string(),
                    },
                );
                false
            }
        }
    }

    /// The role check alone, without the request's token. For checking the
    /// person who approves a gated call.
    pub fn role_allows(&self, role: &str, resource: &str, action: &str) -> bool {
        self.policy.contains(&(role, resource, action))
    }
}

/// Initialise the RBAC enforcer from the embedded policy table.
pub async fn init_enforcer() -> anyhow::Result<CasbinEnforcer> {
    Ok(CasbinEnforcer {
        policy: parse_policy(POLICY)?,
    })
}

/// Check whether `role` has permission to perform `action` on `resource`.
///
/// Returns `Ok(())` if permitted, or an HTTP 403 error if denied.
pub async fn check_permission(
    enforcer: &CasbinEnforcer,
    role: &str,
    resource: &str,
    action: &str,
) -> std::result::Result<(), ApiFailure> {
    if enforcer.role_allows(role, resource, action) && beyond_app_limit(resource, action) {
        return Err(limited_to_apps());
    }
    if enforcer.check(role, resource, action).await {
        Ok(())
    } else {
        Err(forbidden(
            "permission_denied",
            "You do not have permission to perform this action",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn embedded_policy_matches_role_matrix() {
        let enforcer = init_enforcer().await.unwrap();

        // Owners and admins hold full instance permissions.
        for role in ["owner", "admin"] {
            assert!(enforcer.role_allows(role, "instance_settings", "write"));
            assert!(enforcer.role_allows(role, "users", "delete"));
            assert!(enforcer.role_allows(role, "audit_logs", "read"));
            assert!(enforcer.role_allows(role, "api_tokens", "delete"));
        }

        // Developers read pipelines and manage their own API tokens, but cannot
        // touch instance settings, users or integrations.
        assert!(enforcer.role_allows("developer", "pipelines", "read"));
        assert!(enforcer.role_allows("developer", "api_tokens", "write"));
        assert!(!enforcer.role_allows("developer", "instance_settings", "read"));
        assert!(!enforcer.role_allows("developer", "projects", "write"));
        assert!(!enforcer.role_allows("developer", "users", "read"));

        // QA viewers only read pipelines and integrations.
        assert!(enforcer.role_allows("qa_viewer", "pipelines", "read"));
        assert!(!enforcer.role_allows("qa_viewer", "runners", "read"));
        assert!(!enforcer.role_allows("qa_viewer", "api_tokens", "read"));

        // Unknown roles are denied everything.
        assert!(!enforcer.role_allows("stranger", "pipelines", "read"));
    }
}
