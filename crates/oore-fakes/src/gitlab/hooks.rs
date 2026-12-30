//! Project webhooks: the API that manages them,
//! <https://docs.gitlab.com/api/project_webhooks/>, and the events GitLab
//! sends through them,
//! <https://docs.gitlab.com/user/project/integrations/webhook_events/>.

use axum::Router;
use axum::extract::{Path, State as Held};
use axum::response::Response;
use axum::routing::get;
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Value, json};

use super::api::{at_least, visible};
use super::auth::{Caller, Ctx};
use super::http::{Call, Reply, done, message, no_content};
use super::repo::{Stored, ZEROS};
use super::state::{Hook, MergeRequest, Project, Role, State, iso};
use crate::common::{glob, json};

pub(crate) fn router(ctx: Ctx) -> Router {
    Router::new()
        .route("/projects/{id}/hooks", get(list).post(create))
        .route(
            "/projects/{id}/hooks/{hook_id}",
            get(one).put(update).delete(delete),
        )
        .with_state(ctx)
}

fn hook_json(project: &Project, hook: &Hook) -> Value {
    json!({
        "id": hook.id,
        "url": hook.url,
        "name": hook.name,
        "description": hook.description,
        "project_id": project.id,
        "push_events": hook.push_events,
        "push_events_branch_filter": hook.push_events_branch_filter,
        "issues_events": hook.issues_events,
        "confidential_issues_events": false,
        "merge_requests_events": hook.merge_requests_events,
        "tag_push_events": hook.tag_push_events,
        "note_events": hook.note_events,
        "confidential_note_events": false,
        "job_events": hook.job_events,
        "pipeline_events": hook.pipeline_events,
        "wiki_page_events": false,
        "deployment_events": false,
        "releases_events": hook.releases_events,
        "milestone_events": false,
        "feature_flag_events": false,
        "enable_ssl_verification": hook.enable_ssl_verification,
        "repository_update_events": false,
        "alert_status": "executable",
        "disabled_until": null,
        "url_variables": [],
        "created_at": iso(hook.created_at),
        "resource_access_token_events": false,
        "custom_webhook_template": null,
        "custom_headers": [],
        // The secret itself is "not returned in the response".
        "token_present": hook.token.is_some(),
        "signing_token_present": false,
    })
}

/// "You must be an administrator or have the Maintainer or Owner role for
/// the project."
fn managed<'a>(state: &'a State, caller: &Caller, id: &str) -> Result<&'a Project, Response> {
    caller.signed_in()?;
    let project = visible(state, caller, id)?;
    at_least(state, caller, project, Role::Maintainer)?;
    Ok(project)
}

/// Whether the address is on the local network, as
/// <https://docs.gitlab.com/security/webhooks/> lists it: the instance
/// itself, loopback, `0.0.0.0` and the private ranges.
fn is_local(state: &State, url: &reqwest::Url) -> bool {
    let own = reqwest::Url::parse(&state.url).ok();
    if own.as_ref().map(|own| (own.host_str(), own.port())) == Some((url.host_str(), url.port())) {
        return true;
    }
    let host = url.host_str().unwrap_or_default();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            ip.is_loopback() || ip.is_private() || ip.is_unspecified() || ip.is_link_local()
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            ip.is_loopback() || ip.is_unspecified() || (ip.segments()[0] & 0xffc0) == 0xfec0
        }
        Err(_) => host == "localhost" || host.ends_with(".localhost"),
    }
}

/// Refuses an address GitLab would not send to. Not documented: the answer
/// itself. A real GitLab says `422` and "Invalid url given".
fn check_url(state: &State, url: &str) -> Result<(), Response> {
    let refusal = || message(422, "Invalid url given");
    let parsed = reqwest::Url::parse(url).map_err(|_| refusal())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(refusal());
    }
    if !state.allow_local_hooks && is_local(state, &parsed) {
        return Err(refusal());
    }
    Ok(())
}

/// Sets what the request names and leaves the rest.
fn apply(hook: &mut Hook, call: &Call) {
    if let Some(url) = call.text("url") {
        hook.url = url;
    }
    if call.has("name") {
        hook.name = call.text("name");
    }
    if call.has("description") {
        hook.description = call.text("description");
    }
    if call.has("token") {
        hook.token = call.text("token").filter(|token| !token.is_empty());
    }
    if let Some(filter) = call.text("push_events_branch_filter") {
        hook.push_events_branch_filter = filter;
    }
    for (name, flag) in [
        ("push_events", &mut hook.push_events),
        ("tag_push_events", &mut hook.tag_push_events),
        ("merge_requests_events", &mut hook.merge_requests_events),
        ("note_events", &mut hook.note_events),
        ("issues_events", &mut hook.issues_events),
        ("pipeline_events", &mut hook.pipeline_events),
        ("job_events", &mut hook.job_events),
        ("releases_events", &mut hook.releases_events),
        ("enable_ssl_verification", &mut hook.enable_ssl_verification),
    ] {
        if let Some(value) = call.flag(name) {
            *flag = value;
        }
    }
}

async fn list(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = managed(&state, &caller, &id)?;
        let shown = project
            .hooks
            .iter()
            .map(|hook| hook_json(project, hook))
            .collect();
        Ok(super::http::page(
            &state.url,
            &call,
            shown,
            super::http::Totals::Shown,
        ))
    })())
}

fn find<'a>(project: &'a Project, hook_id: &str) -> Result<&'a Hook, Response> {
    project
        .hooks
        .iter()
        .find(|hook| hook_id.parse() == Ok(hook.id))
        .ok_or_else(|| message(404, "404 Not found"))
}

async fn one(
    Held(ctx): Held<Ctx>,
    Path((id, hook_id)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = managed(&state, &caller, &id)?;
        Ok(json(200, hook_json(project, find(project, &hook_id)?)))
    })())
}

/// `POST /projects/:id/hooks`.
async fn create(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (mut state, caller) = ctx.enter(&call, &[])?;
        let project_id = managed(&state, &caller, &id)?.id;
        let url = call.required("url")?;
        check_url(&state, &url)?;
        let mut hook = Hook::new(&url);
        apply(&mut hook, &call);
        hook.id = state.next_id();
        hook.created_at = ctx.clock.now();
        let project = state.project_mut(project_id);
        project.hooks.push(hook.clone());
        Ok(json(201, hook_json(project, &hook)))
    })())
}

/// `PUT /projects/:id/hooks/:hook_id`.
async fn update(
    Held(ctx): Held<Ctx>,
    Path((id, hook_id)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (mut state, caller) = ctx.enter(&call, &[])?;
        let project = managed(&state, &caller, &id)?;
        let (project_id, hook_id) = (project.id, find(project, &hook_id)?.id);
        if let Some(url) = call.text("url") {
            check_url(&state, &url)?;
        }
        let project = state.project_mut(project_id);
        let hook = project
            .hooks
            .iter_mut()
            .find(|hook| hook.id == hook_id)
            .ok_or_else(|| message(404, "404 Not found"))?;
        apply(hook, &call);
        let hook = hook.clone();
        Ok(json(200, hook_json(project, &hook)))
    })())
}

async fn delete(
    Held(ctx): Held<Ctx>,
    Path((id, hook_id)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (mut state, caller) = ctx.enter(&call, &[])?;
        let project = managed(&state, &caller, &id)?;
        let (project_id, hook_id) = (project.id, find(project, &hook_id)?.id);
        state
            .project_mut(project_id)
            .hooks
            .retain(|hook| hook.id != hook_id);
        Ok(no_content())
    })())
}

/// A random UUID, as GitLab puts in its delivery headers.
pub(crate) fn uuid() -> String {
    let mut bytes = [0u8; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system's random numbers");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// Something that happened in a project, as GitLab tells a webhook.
#[derive(Clone, Debug)]
pub struct Event {
    pub project_id: u64,
    /// The `X-Gitlab-Event` header: `Push Hook`, `Tag Push Hook` or
    /// `Merge Request Hook`.
    pub name: String,
    /// The JSON body.
    pub payload: Value,
    /// The `X-Gitlab-Event-UUID` header.
    pub event_uuid: String,
    /// The `Idempotency-Key` header: the same each time this event is sent
    /// again, which is how a receiver tells a retry from a new event.
    pub idempotency_key: String,
    /// The branch of a push, which a hook's branch filter looks at.
    pub(crate) branch: Option<String>,
}

impl Event {
    fn new(project_id: u64, name: &str, payload: Value, branch: Option<String>) -> Self {
        Self {
            project_id,
            name: name.to_string(),
            payload,
            event_uuid: uuid(),
            idempotency_key: uuid(),
            branch,
        }
    }

    /// Whether GitLab sends this event to the hook.
    pub(crate) fn wanted_by(&self, hook: &Hook) -> bool {
        match self.name.as_str() {
            "Push Hook" => {
                let filter = hook.push_events_branch_filter.as_str();
                hook.push_events
                    && (filter.is_empty()
                        || self
                            .branch
                            .as_deref()
                            .is_some_and(|branch| glob(filter, branch)))
            }
            "Tag Push Hook" => hook.tag_push_events,
            "Merge Request Hook" => hook.merge_requests_events,
            _ => false,
        }
    }
}

/// What a webhook's receiver answered.
#[derive(Clone, Debug)]
pub struct Delivered {
    /// The hook the event went through, when it went through one.
    pub hook_id: Option<u64>,
    pub url: String,
    /// `0` when the receiver could not be reached.
    pub status: u16,
    pub body: String,
}

impl State {
    /// The `project` object of a webhook payload.
    fn hook_project(&self, project: &Project) -> Value {
        let full_path = self.full_path(project);
        let web_url = self.project_web_url(project);
        let host = self.url.split("//").nth(1).unwrap_or_default();
        let ssh = format!("git@{host}:{full_path}.git");
        let namespace = match project.namespace {
            super::state::Namespace::User(id) => self.user(id).map(|user| user.name.clone()),
            super::state::Namespace::Group(id) => self.group(id).map(|group| group.name.clone()),
        };
        let default_branch = project
            .repo
            .branches
            .contains_key(&project.default_branch)
            .then(|| project.default_branch.clone());
        json!({
            "id": project.id,
            "name": project.name,
            "description": project.description,
            "web_url": web_url,
            "avatar_url": null,
            "git_ssh_url": ssh,
            "git_http_url": format!("{web_url}.git"),
            "namespace": namespace,
            "visibility_level": project.visibility.level(),
            "path_with_namespace": full_path,
            "default_branch": default_branch,
            "ci_config_path": null,
            "homepage": web_url,
            "url": ssh,
            "ssh_url": ssh,
            "http_url": format!("{web_url}.git"),
        })
    }

    fn hook_commit(&self, project: &Project, commit: &Stored) -> Value {
        json!({
            "id": commit.id,
            "message": commit.message,
            "title": commit.title(),
            "timestamp": chrono::DateTime::from_timestamp(commit.at, 0)
                .unwrap_or_default()
                .to_rfc3339(),
            "url": format!("{}/-/commit/{}", self.project_web_url(project), commit.id),
            "author": { "name": commit.author_name, "email": commit.author_email },
        })
    }

    /// A push or tag push event. `new_commits` come oldest first.
    pub(crate) fn push_event(
        &self,
        project: &Project,
        user_id: u64,
        git_ref: &str,
        before: Option<&str>,
        after: Option<&str>,
        new_commits: &[Stored],
    ) -> Event {
        let tag = git_ref.starts_with("refs/tags/");
        let kind = if tag { "tag_push" } else { "push" };
        let user = self.user(user_id);
        // "If you push more than 20 commits at once, the commits attribute
        // [...] contains information about the newest 20 commits only."
        let listed = &new_commits[new_commits.len().saturating_sub(20)..];
        let commits: Vec<Value> = listed
            .iter()
            .map(|commit| {
                let (added, modified, removed) = project.repo.changed(commit);
                let mut body = self.hook_commit(project, commit);
                body["added"] = json!(added);
                body["modified"] = json!(modified);
                body["removed"] = json!(removed);
                body
            })
            .collect();
        let web_url = self.project_web_url(project);
        let hook_project = self.hook_project(project);
        let payload = json!({
            "object_kind": kind,
            "event_name": kind,
            "before": before.unwrap_or(ZEROS),
            "after": after.unwrap_or(ZEROS),
            "ref": git_ref,
            "ref_protected": git_ref == format!("refs/heads/{}", project.default_branch),
            // "In the payload for a deleted branch [...] checkout_sha is null."
            "checkout_sha": after,
            "message": null,
            "user_id": user_id,
            "user_name": user.map(|user| user.name.clone()),
            "user_username": user.map(|user| user.username.clone()),
            // Not documented for this field: a user without a public email.
            // GitLab sends an empty string.
            "user_email": user.and_then(|user| user.public_email.clone()).unwrap_or_default(),
            "user_avatar": self.user_json(user_id)["avatar_url"],
            "project_id": project.id,
            "project": hook_project,
            "commits": commits,
            "total_commits_count": new_commits.len(),
            "push_options": {},
            "repository": {
                "name": project.name,
                "url": hook_project["git_ssh_url"],
                "description": project.description,
                "homepage": web_url,
                "git_http_url": hook_project["git_http_url"],
                "git_ssh_url": hook_project["git_ssh_url"],
                "visibility_level": project.visibility.level(),
            },
        });
        let name = if tag { "Tag Push Hook" } else { "Push Hook" };
        let branch = git_ref.strip_prefix("refs/heads/").map(str::to_string);
        Event::new(project.id, name, payload, branch)
    }

    /// A merge request event. `oldrev` is the head the source branch had
    /// before the push that caused an `update`.
    pub(crate) fn merge_request_event(
        &self,
        mr: &MergeRequest,
        user_id: u64,
        action: &str,
        oldrev: Option<&str>,
        now: i64,
    ) -> Option<Event> {
        let target = self.project(mr.target_project_id)?;
        let source = self.project(mr.source_project_id)?;
        let user = self.user(user_id)?;
        // "If an author has no public email listed in their GitLab profile,
        // the email attribute in the webhook payload displays a value of
        // [REDACTED]."
        let email = user
            .public_email
            .clone()
            .unwrap_or_else(|| "[REDACTED]".to_string());
        let state_id = match mr.state.as_str() {
            "opened" => 1,
            "closed" => 2,
            "merged" => 3,
            _ => 4,
        };
        let mut attributes = json!({
            "author_id": mr.author_id,
            "created_at": iso(mr.created_at),
            "description": mr.description,
            "draft": mr.draft,
            "head_pipeline_id": null,
            "id": mr.id,
            "iid": mr.iid,
            "last_edited_at": null,
            "last_edited_by_id": null,
            "merge_commit_sha": mr.merge_commit_sha,
            "merged_at": mr.merged_at.map(iso),
            "merge_error": null,
            "merge_params": {},
            "merge_status": "can_be_merged",
            "merge_user_id": null,
            "merge_when_pipeline_succeeds": false,
        });
        // In two parts: one `json!` this long outgrows the macro's limit.
        let rest = json!({
            "milestone_id": null,
            "source_branch": mr.source_branch,
            "source_project_id": mr.source_project_id,
            "squash_commit_sha": null,
            "state_id": state_id,
            "target_branch": mr.target_branch,
            "target_branch_protected": mr.target_branch == target.default_branch,
            "target_project_id": mr.target_project_id,
            "time_estimate": 0,
            "title": mr.title,
            "updated_at": iso(mr.updated_at),
            "updated_by_id": null,
            "prepared_at": iso(mr.created_at),
            "assignee_ids": [],
            "blocking_discussions_resolved": true,
            "detailed_merge_status": if mr.state == "opened" { "mergeable" } else { "not_open" },
            "first_contribution": false,
            "labels": [],
            "last_commit": source
                .repo
                .get(&mr.sha)
                .map(|commit| self.hook_commit(source, commit)),
            "reviewer_ids": [],
            "source": self.hook_project(source),
            "state": mr.state,
            "system": false,
            "target": self.hook_project(target),
            "time_change": 0,
            "total_time_spent": 0,
            "url": format!("{}/-/merge_requests/{}", self.project_web_url(target), mr.iid),
            "work_in_progress": mr.draft,
            "action": action,
            "actioned_at": iso(now),
        });
        if let (Some(attributes), Value::Object(rest)) = (attributes.as_object_mut(), rest) {
            attributes.extend(rest);
        }
        // `oldrev` is one of the "conditional fields": there only when the
        // event is about new commits in the source branch.
        if let Some(oldrev) = oldrev {
            attributes["oldrev"] = json!(oldrev);
        }
        let payload = json!({
            "object_kind": "merge_request",
            "event_type": "merge_request",
            "user": {
                "id": user.id,
                "name": user.name,
                "username": user.username,
                "avatar_url": self.user_json(user.id)["avatar_url"],
                "email": email,
            },
            // "project: The target project."
            "project": self.hook_project(target),
            "object_attributes": attributes,
            "labels": [],
            "changes": {},
            "assignees": [],
            "reviewers": [],
            "repository": {
                "name": target.name,
                "url": self.hook_project(target)["git_ssh_url"],
                "description": target.description,
                "homepage": self.project_web_url(target),
            },
        });
        Some(Event::new(target.id, "Merge Request Hook", payload, None))
    }
}

/// Sends the event as GitLab sends a webhook, with the headers of
/// <https://docs.gitlab.com/user/project/integrations/webhooks/#delivery-headers>.
pub(crate) async fn post(
    instance: &str,
    version: &str,
    url: &str,
    token: Option<&str>,
    event: &Event,
    hook_id: Option<u64>,
    now: i64,
) -> Delivered {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("an HTTP client for webhooks");
    let number = super::state::version_number(version);
    let mut request = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("User-Agent", format!("GitLab/{version}"))
        .header("X-Gitlab-Event", &event.name)
        .header("X-Gitlab-Webhook-UUID", uuid())
        .header("X-Gitlab-Instance", instance)
        .header("X-Gitlab-Event-UUID", &event.event_uuid)
        .body(event.payload.to_string());
    // "Included only when a secret token is configured", and "sent as
    // plain text".
    if let Some(token) = token {
        request = request.header("X-Gitlab-Token", token);
    }
    // Introduced in GitLab 17.4.
    if number >= (17, 4) {
        request = request.header("Idempotency-Key", &event.idempotency_key);
    }
    // Introduced in GitLab 19.0: "Equal to Idempotency-Key."
    if number >= (19, 0) {
        request = request
            .header("webhook-id", &event.idempotency_key)
            .header("webhook-timestamp", now.to_string());
    }
    let (status, body) = match request.send().await {
        Ok(response) => (
            response.status().as_u16(),
            response.text().await.unwrap_or_default(),
        ),
        Err(error) => (0, error.to_string()),
    };
    Delivered {
        hook_id,
        url: url.to_string(),
        status,
        body,
    }
}
