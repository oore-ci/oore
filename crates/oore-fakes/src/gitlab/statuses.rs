//! Commit statuses, <https://docs.gitlab.com/api/commits/#commit-status>,
//! and how they attach to pipelines,
//! <https://docs.gitlab.com/ci/ci_cd_for_external_repos/external_commit_statuses/>.

use axum::Router;
use axum::extract::{Path, State as Held};
use axum::response::Response;
use axum::routing::{get, post};
use serde_json::{Value, json};

use super::api::{at_least, visible};
use super::auth::Ctx;
use super::http::{Call, Reply, Totals, bad_parameter, done, invalid, message, not_found, page};
use super::state::{Pipeline, Project, Role, State, Status, Visibility, iso, iso_opt};
use crate::common::json;

const STATES: [&str; 6] = [
    "pending", "running", "success", "failed", "canceled", "skipped",
];
/// "Must be 255 characters or fewer", for `description`, `ref` and
/// `target_url` alike.
const LONGEST: usize = 255;

pub(crate) fn router(ctx: Ctx) -> Router {
    Router::new()
        .route("/projects/{id}/statuses/{sha}", post(set_status))
        .route(
            "/projects/{id}/repository/commits/{sha}/statuses",
            get(list_statuses),
        )
        .with_state(ctx)
}

/// What a pipeline shows for the statuses it holds.
pub(crate) fn pipeline_status(project: &Project, pipeline_id: u64) -> &'static str {
    let states: Vec<&str> = project
        .statuses
        .iter()
        .filter(|status| status.pipeline_id == pipeline_id && !status.retried)
        .map(|status| status.state.as_str())
        .collect();
    for state in ["running", "pending", "failed", "canceled", "success"] {
        if states.contains(&state) {
            return state;
        }
    }
    if states.is_empty() {
        "created"
    } else {
        "skipped"
    }
}

fn status_json(state: &State, status: &Status) -> Value {
    json!({
        "id": status.id,
        "sha": status.sha,
        "ref": status.git_ref,
        "status": status.state,
        "name": status.name,
        "target_url": status.target_url,
        "description": status.description,
        "created_at": iso(status.created_at),
        "started_at": iso_opt(status.started_at),
        "finished_at": iso_opt(status.finished_at),
        "allow_failure": false,
        "coverage": status.coverage,
        "pipeline_id": status.pipeline_id,
        "author": state.user_json(status.author_id),
    })
}

/// The event GitLab fires on a job to reach `wanted`, and whether a job in
/// state `from` takes it. Not in the API documents: a real GitLab refuses a
/// status it cannot move to with `400` and "Cannot transition status via
/// :run from :running", most often seen when the same state is posted twice.
fn transition(from: &str, wanted: &str) -> Result<(), String> {
    let (event, allowed): (&str, &[&str]) = match wanted {
        "pending" => ("enqueue", &["created"]),
        "running" => ("run", &["created", "pending"]),
        "success" => ("success", &["created", "pending", "running"]),
        "failed" => ("drop", &["created", "pending", "running"]),
        "canceled" => ("cancel", &["created", "pending", "running"]),
        _ => ("skip", &["created", "pending"]),
    };
    if allowed.contains(&from) {
        Ok(())
    } else {
        Err(format!(
            "Cannot transition status via :{event} from :{from} (Reason(s): Status cannot transition via \"{event}\")"
        ))
    }
}

/// `POST /projects/:id/statuses/:sha`.
async fn set_status(
    Held(ctx): Held<Ctx>,
    Path((id, sha)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (mut state, caller) = ctx.enter(&call, &[])?;
        let now = ctx.clock.now();
        let author = caller.signed_in()?;
        let project = visible(&state, &caller, &id)?;
        // "Create commit status" needs the Developer role.
        at_least(&state, &caller, project, Role::Developer)?;
        let project_id = project.id;
        let commit = project
            .repo
            .by_sha(&sha)
            .ok_or_else(|| not_found("Commit"))?
            .id
            .clone();

        let wanted = call.required("state")?;
        if !STATES.contains(&wanted.as_str()) {
            return Err(bad_parameter("state does not have a valid value"));
        }
        // "If both are set, name is used. If neither is set, the value is
        // default."
        let name = call
            .text("name")
            .or_else(|| call.text("context"))
            .unwrap_or_else(|| "default".to_string());
        let description = call.text("description");
        let target_url = call.text("target_url");
        for (field, value) in [
            ("description", &description),
            ("ref", &call.text("ref")),
            ("target_url", &target_url),
        ] {
            if value
                .as_ref()
                .is_some_and(|value| value.chars().count() > LONGEST)
            {
                return Err(invalid(field, "is too long (maximum is 255 characters)"));
            }
        }

        // "Existing pipelines are searched first to append the job to":
        // the one `pipeline_id` names, else the most recent for the SHA and
        // the ref.
        let asked_pipeline = call.number("pipeline_id");
        let existing = match asked_pipeline {
            Some(wanted) => Some(
                project
                    .pipelines
                    .iter()
                    .find(|pipeline| pipeline.id == wanted && pipeline.sha == commit)
                    .ok_or_else(|| not_found("Pipeline"))?
                    .clone(),
            ),
            None => project
                .pipelines
                .iter()
                .rev()
                .find(|pipeline| {
                    pipeline.sha == commit
                        && call
                            .text("ref")
                            .is_none_or(|git_ref| pipeline.git_ref == git_ref)
                })
                .cloned(),
        };
        // Not documented: the ref of a status posted without one. GitLab
        // takes the pipeline's, else a branch that holds the commit, and
        // answers 404 when there is none.
        let git_ref = call
            .text("ref")
            .or_else(|| existing.as_ref().map(|pipeline| pipeline.git_ref.clone()))
            .or_else(|| {
                project
                    .repo
                    .branches
                    .keys()
                    .find(|branch| project.repo.branch_contains(branch, &commit))
                    .cloned()
            })
            .ok_or_else(|| not_found("References for commit"))?;

        if state.busy_statuses > 0 {
            state.busy_statuses -= 1;
            // "If an update is already in progress for a SHA/ref
            // combination, a 409 error is returned." The wording of the
            // body is not documented.
            return Err(message(
                409,
                "Status update for this SHA and ref is already in progress",
            ));
        }

        let pipeline_id = match existing {
            Some(pipeline) => pipeline.id,
            None => {
                let pipeline_id = state.next_id();
                state.project_mut(project_id).pipelines.push(Pipeline {
                    id: pipeline_id,
                    sha: commit.clone(),
                    git_ref: git_ref.clone(),
                    source: "external".to_string(),
                });
                pipeline_id
            }
        };

        // "If a running or pending job with the same name, user, and sha
        // already exists in the target pipeline, GitLab updates its status."
        // Any other post of that name makes a new job and hides the old one.
        let new_id = state.next_id();
        let project = state.project_mut(project_id);
        let same_name = |status: &&mut Status| {
            status.pipeline_id == pipeline_id && status.name == name && !status.retried
        };
        let open = project
            .statuses
            .iter_mut()
            .filter(same_name)
            .find(|status| {
                matches!(status.state.as_str(), "pending" | "running") && status.author_id == author
            });
        let from = open
            .as_ref()
            .map_or("created", |status| status.state.as_str());
        transition(from, &wanted).map_err(|refusal| message(400, &refusal))?;

        let started = matches!(wanted.as_str(), "running");
        let finished = !matches!(wanted.as_str(), "pending" | "running");
        let updated = match open {
            Some(status) => {
                status.state = wanted;
                // An update that leaves these out keeps what the job had.
                if description.is_some() {
                    status.description = description;
                }
                if target_url.is_some() {
                    status.target_url = target_url;
                }
                if let Some(coverage) = call.float("coverage") {
                    status.coverage = Some(coverage);
                }
                if started {
                    status.started_at = Some(now);
                }
                if finished {
                    status.finished_at = Some(now);
                }
                status.clone()
            }
            None => {
                for older in project.statuses.iter_mut().filter(same_name) {
                    older.retried = true;
                }
                let status = Status {
                    id: new_id,
                    sha: commit,
                    name,
                    state: wanted,
                    git_ref,
                    description,
                    target_url,
                    coverage: call.float("coverage"),
                    pipeline_id,
                    author_id: author,
                    created_at: now,
                    started_at: started.then_some(now),
                    finished_at: finished.then_some(now),
                    retried: false,
                };
                project.statuses.push(status.clone());
                status
            }
        };
        project.last_activity_at = now;
        Ok(json(201, status_json(&state, &updated)))
    })())
}

/// `GET /projects/:id/repository/commits/:sha/statuses`.
async fn list_statuses(
    Held(ctx): Held<Ctx>,
    Path((id, sha)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = visible(&state, &caller, &id)?;
        // "View commit status" needs the Reporter role, except where the
        // project is public.
        if project.visibility != Visibility::Public {
            at_least(&state, &caller, project, Role::Reporter)?;
        }
        let sha = project
            .repo
            .by_sha(&sha)
            .map_or(sha, |commit| commit.id.clone());
        let all = call.flag("all").unwrap_or(false);
        // "ref: Name of the branch or tag. Default is the default branch."
        let git_ref = call
            .text("ref")
            .unwrap_or_else(|| project.default_branch.clone());
        let name = call.text("name");
        let stage = call.text("stage");
        let pipeline = call.number("pipeline_id");
        let mut found: Vec<&Status> = project
            .statuses
            .iter()
            .filter(|status| status.sha == sha && status.git_ref == git_ref)
            .filter(|status| all || !status.retried)
            .filter(|status| name.as_ref().is_none_or(|name| status.name == *name))
            // Every commit status is a job in the `external` stage.
            .filter(|_| stage.as_deref().is_none_or(|stage| stage == "external"))
            .filter(|status| pipeline.is_none_or(|id| status.pipeline_id == id))
            .collect();
        match call.text("order_by").as_deref() {
            Some("pipeline_id") => found.sort_by_key(|status| (status.pipeline_id, status.id)),
            _ => found.sort_by_key(|status| status.id),
        }
        if call.descending(false) {
            found.reverse();
        }
        let shown = found
            .into_iter()
            .map(|status| status_json(&state, status))
            .collect();
        Ok(page(&state.url, &call, shown, Totals::Shown))
    })())
}
