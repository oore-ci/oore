//! Builds as agents see them, without large fields such as
//! `config_snapshot`.

use oore_contract::{
    Build, BuildApproval, BuildQueueEstimate, BuildReference, BuildReleaseOutcome,
    RunnerPolicyBlockReason, StepResult,
};
use schemars::JsonSchema;
use serde::Serialize;

/// One build in a list.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BuildRow {
    pub id: String,
    pub build_number: i64,
    pub status: String,
    pub project_id: String,
    pub pipeline_id: String,
    pub app_name: Option<String>,
    pub pipeline_name: Option<String>,
    pub branch: Option<String>,
    pub commit_sha: Option<String>,
    pub commit_title: Option<String>,
    pub workflow: Option<String>,
    pub trigger_type: String,
    pub trigger_actor: Option<String>,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub failed_step: Option<Step>,
    pub current_step: Option<Step>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct Step {
    pub name: String,
    pub status: String,
    pub exit_code: Option<i32>,
    pub duration_ms: Option<i64>,
}

/// One build in full.
#[derive(Debug, Serialize, JsonSchema)]
pub struct BuildView {
    #[serde(flatten)]
    pub row: BuildRow,
    pub commit_author: Option<String>,
    pub version_name: Option<String>,
    pub version_code: Option<i64>,
    pub exit_code: Option<i32>,
    pub queued_at: i64,
    pub updated_at: i64,
    /// A rehearsal checks the store release and submits nothing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    #[schemars(default)]
    pub rehearsal: bool,
    pub changelog: Option<String>,
    pub store_notes: Option<String>,
    /// The build this one repeats or retries.
    pub source_build_id: Option<String>,
    pub retry_steps: Option<Vec<String>>,
    pub runner_id: Option<String>,
    pub runner_name: Option<String>,
    pub approval: Option<BuildApproval>,
    /// How far the store release got.
    pub release_outcome: Option<BuildReleaseOutcome>,
    pub superseded_by: Option<BuildReference>,
    pub runner_policy_block_reason: Option<RunnerPolicyBlockReason>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(default)]
    pub steps: Vec<Step>,
    /// Where a queued build stands.
    pub queue: Option<BuildQueueEstimate>,
    /// Steps that can run again without rebuilding.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    #[schemars(default)]
    pub retryable_steps: Vec<String>,
}

impl From<&StepResult> for Step {
    fn from(step: &StepResult) -> Self {
        Self {
            name: step.name.clone(),
            status: step.status.clone(),
            exit_code: step.exit_code,
            duration_ms: Some(step.duration_ms),
        }
    }
}

impl From<Build> for BuildRow {
    fn from(build: Build) -> Self {
        let steps = build.step_results.unwrap_or_default();
        let step = |status: &str| {
            steps
                .iter()
                .find(|step| step.status == status)
                .map(|step| Step {
                    duration_ms: None,
                    ..step.into()
                })
        };
        let failed_step = step("failed");
        let current_step = match failed_step {
            Some(_) => None,
            None => step("running"),
        };
        let (app_name, pipeline_name) = build
            .context
            .map(|context| (context.project_name, context.pipeline_name))
            .unwrap_or_default();
        Self {
            id: build.id,
            build_number: build.build_number,
            status: build.status,
            project_id: build.project_id,
            pipeline_id: build.pipeline_id,
            app_name,
            pipeline_name,
            branch: build.branch,
            commit_sha: build.commit_sha.map(|sha| sha.chars().take(12).collect()),
            commit_title: build.commit_title,
            workflow: build.workflow,
            trigger_type: build.trigger_type,
            trigger_actor: build.trigger_actor,
            created_at: build.created_at,
            started_at: build.started_at,
            finished_at: build.finished_at,
            failed_step,
            current_step,
        }
    }
}

impl From<Build> for BuildView {
    fn from(mut build: Build) -> Self {
        Self {
            commit_author: build.commit_author.take(),
            version_name: build.version_name.take(),
            version_code: build.version_code,
            exit_code: build.exit_code,
            queued_at: build.queued_at,
            updated_at: build.updated_at,
            rehearsal: build.rehearsal,
            changelog: build.changelog.take(),
            store_notes: build.store_notes.take(),
            source_build_id: build.source_build_id.take(),
            retry_steps: build.retry_steps.take(),
            runner_id: build.runner_id.take(),
            runner_name: build
                .context
                .as_mut()
                .and_then(|context| context.runner_name.take()),
            approval: build.approval.take(),
            release_outcome: build.release_outcome,
            superseded_by: build.superseded_by.take(),
            runner_policy_block_reason: build.runner_policy_block_reason,
            steps: build
                .step_results
                .iter()
                .flatten()
                .map(Step::from)
                .collect(),
            queue: None,
            retryable_steps: Vec::new(),
            row: build.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn views_drop_the_config_snapshot_and_name_the_failed_step() {
        let build: Build = serde_json::from_value(json!({
            "id": "b1", "project_id": "p1", "pipeline_id": "pl1", "build_number": 7,
            "status": "failed", "trigger_type": "manual",
            "queued_at": 0, "created_at": 0, "updated_at": 0,
            "config_snapshot": {"huge": "x".repeat(10_000)},
            "commit_sha": "0123456789abcdef0123",
            "context": {"project_name": "Kite", "pipeline_name": "Android"},
            "step_results": [
                {"name": "Install", "status": "succeeded", "started_at": 0, "finished_at": 0, "duration_ms": 10},
                {"name": "Build", "status": "failed", "exit_code": 1, "started_at": 0, "finished_at": 0, "duration_ms": 20}
            ]
        }))
        .unwrap();
        let view = serde_json::to_value(BuildView::from(build)).unwrap();
        assert!(!view.to_string().contains("xxx"));
        assert_eq!(view["commit_sha"], "0123456789ab");
        assert_eq!(view["app_name"], "Kite");
        assert_eq!(
            view["failed_step"],
            json!({"name": "Build", "status": "failed", "exit_code": 1, "duration_ms": null})
        );
        assert_eq!(view["steps"].as_array().unwrap().len(), 2);
        assert!(view.get("rehearsal").is_none());
    }
}
