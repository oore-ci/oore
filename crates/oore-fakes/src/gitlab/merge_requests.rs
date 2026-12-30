//! Merge requests and their comments,
//! <https://docs.gitlab.com/api/merge_requests/> and
//! <https://docs.gitlab.com/api/notes/#merge-requests>.

use axum::Router;
use axum::extract::{Path, State as Held};
use axum::response::Response;
use axum::routing::get;
use serde_json::{Value, json};

use super::api::{at_least, may_read_code, visible};
use super::auth::{Caller, Ctx};
use super::http::{Call, Reply, Totals, done, forbidden, invalid, message, no_content, page};
use super::state::{MergeRequest, Note, Project, Role, State, iso, iso_opt};
use crate::common::json;

pub(crate) fn router(ctx: Ctx) -> Router {
    Router::new()
        .route("/projects/{id}/merge_requests", get(list))
        .route("/projects/{id}/merge_requests/{iid}", get(one))
        .route(
            "/projects/{id}/merge_requests/{iid}/notes",
            get(notes).post(add_note),
        )
        .route(
            "/projects/{id}/merge_requests/{iid}/notes/{note_id}",
            get(note).put(edit_note).delete(delete_note),
        )
        .route(
            "/projects/{id}/repository/commits/{sha}/merge_requests",
            get(of_commit),
        )
        .with_state(ctx)
}

pub(crate) fn merge_request_json(state: &State, project: &Project, mr: &MergeRequest) -> Value {
    let full_path = state.full_path(project);
    let mut body = json!({
        "id": mr.id,
        "iid": mr.iid,
        "project_id": project.id,
        "title": mr.title,
        "description": mr.description,
        "state": mr.state,
        "created_at": iso(mr.created_at),
        "updated_at": iso(mr.updated_at),
        "merged_by": null,
        "merge_user": null,
        "merged_at": iso_opt(mr.merged_at),
        "closed_by": null,
        "closed_at": null,
        "target_branch": mr.target_branch,
        "source_branch": mr.source_branch,
        "user_notes_count": mr.notes.iter().filter(|note| !note.system).count(),
        "upvotes": 0,
        "downvotes": 0,
        "author": state.user_json(mr.author_id),
        "assignees": [],
        "assignee": null,
        "reviewers": [],
        "source_project_id": mr.source_project_id,
        "target_project_id": mr.target_project_id,
        "labels": [],
        "draft": mr.draft,
        "work_in_progress": mr.draft,
        "milestone": null,
        "merge_when_pipeline_succeeds": false,
    });
    // In two parts: one `json!` this long outgrows the macro's limit.
    let rest = json!({
        "merge_status": "can_be_merged",
        "detailed_merge_status": if mr.state == "opened" { "mergeable" } else { "not_open" },
        "sha": mr.sha,
        "merge_commit_sha": mr.merge_commit_sha,
        "squash_commit_sha": null,
        "discussion_locked": null,
        "should_remove_source_branch": null,
        "force_remove_source_branch": false,
        "reference": format!("!{}", mr.iid),
        "references": {
            "short": format!("!{}", mr.iid),
            "relative": format!("!{}", mr.iid),
            "full": format!("{full_path}!{}", mr.iid),
        },
        "web_url": format!("{}/-/merge_requests/{}", state.project_web_url(project), mr.iid),
        "time_stats": {
            "time_estimate": 0,
            "total_time_spent": 0,
            "human_time_estimate": null,
            "human_total_time_spent": null,
        },
        "squash": false,
        "has_conflicts": false,
        "blocking_discussions_resolved": true,
    });
    if let (Some(body), Value::Object(rest)) = (body.as_object_mut(), rest) {
        body.extend(rest);
    }
    body
}

/// The project, for a caller who may read its merge requests.
fn readable<'a>(state: &'a State, caller: &Caller, id: &str) -> Result<&'a Project, Response> {
    let project = visible(state, caller, id)?;
    may_read_code(state, caller, project)?;
    Ok(project)
}

fn find<'a>(project: &'a Project, iid: &str) -> Result<&'a MergeRequest, Response> {
    project
        .merge_requests
        .iter()
        .find(|mr| iid.parse() == Ok(mr.iid))
        .ok_or_else(|| message(404, "404 Not found"))
}

/// `GET /projects/:id/merge_requests`.
async fn list(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = readable(&state, &caller, &id)?;
        let wanted_state = call.text("state").filter(|state| state != "all");
        let source = call.text("source_branch");
        let target = call.text("target_branch");
        let search = call.text("search").map(|text| text.to_lowercase());
        let iids: Vec<u64> = call
            .query
            .iter()
            .filter(|(name, _)| name == "iids[]")
            .filter_map(|(_, value)| value.parse().ok())
            .collect();
        let mut found: Vec<&MergeRequest> = project
            .merge_requests
            .iter()
            .filter(|mr| wanted_state.as_ref().is_none_or(|state| mr.state == *state))
            .filter(|mr| source.as_ref().is_none_or(|b| mr.source_branch == *b))
            .filter(|mr| target.as_ref().is_none_or(|b| mr.target_branch == *b))
            .filter(|mr| iids.is_empty() || iids.contains(&mr.iid))
            .filter(|mr| {
                search.as_ref().is_none_or(|text| {
                    mr.title.to_lowercase().contains(text)
                        || mr.description.to_lowercase().contains(text)
                })
            })
            .collect();
        match call.text("order_by").as_deref() {
            Some("updated_at") => found.sort_by_key(|mr| (mr.updated_at, mr.id)),
            _ => found.sort_by_key(|mr| (mr.created_at, mr.id)),
        }
        if call.descending(true) {
            found.reverse();
        }
        let shown = found
            .into_iter()
            .map(|mr| merge_request_json(&state, project, mr))
            .collect();
        Ok(page(&state.url, &call, shown, Totals::Shown))
    })())
}

/// `GET /projects/:id/merge_requests/:merge_request_iid`.
async fn one(
    Held(ctx): Held<Ctx>,
    Path((id, iid)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = readable(&state, &caller, &id)?;
        let mr = find(project, &iid)?;
        Ok(json(200, merge_request_json(&state, project, mr)))
    })())
}

/// `GET /projects/:id/repository/commits/:sha/merge_requests`: those whose
/// latest version holds the commit, or whose merge commit it is.
async fn of_commit(
    Held(ctx): Held<Ctx>,
    Path((id, sha)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = readable(&state, &caller, &id)?;
        let wanted_state = call.text("state");
        let sha = project
            .repo
            .by_sha(&sha)
            .map_or(sha, |commit| commit.id.clone());
        let holds = |mr: &&MergeRequest| {
            if mr.merge_commit_sha.as_deref() == Some(sha.as_str()) {
                return true;
            }
            let Some(source) = state.project(mr.source_project_id) else {
                return false;
            };
            // What the target had before the merge, or has now.
            let target = match mr
                .merge_commit_sha
                .as_ref()
                .and_then(|merge| project.repo.get(merge))
            {
                Some(merge) => merge.parents.first().cloned(),
                None => project.repo.branches.get(&mr.target_branch).cloned(),
            };
            source
                .repo
                .between(&target.unwrap_or_default(), &mr.sha)
                .iter()
                .any(|commit| commit.id == sha)
        };
        let shown = project
            .merge_requests
            .iter()
            .filter(holds)
            .filter(|mr| wanted_state.as_ref().is_none_or(|state| mr.state == *state))
            .map(|mr| merge_request_json(&state, project, mr))
            .collect();
        Ok(page(&state.url, &call, shown, Totals::Shown))
    })())
}

fn note_json(state: &State, project: &Project, mr: &MergeRequest, note: &Note) -> Value {
    json!({
        "id": note.id,
        "type": null,
        "body": note.body,
        "attachment": null,
        "author": state.user_json(note.author_id),
        "created_at": iso(note.created_at),
        "updated_at": iso(note.updated_at),
        "system": note.system,
        "noteable_id": mr.id,
        "noteable_type": "MergeRequest",
        "project_id": project.id,
        "noteable_iid": mr.iid,
        "resolvable": false,
        "confidential": false,
        "internal": false,
        "imported": false,
    })
}

/// `GET /projects/:id/merge_requests/:merge_request_iid/notes`, newest
/// first unless `sort=asc`.
async fn notes(
    Held(ctx): Held<Ctx>,
    Path((id, iid)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = readable(&state, &caller, &id)?;
        let mr = find(project, &iid)?;
        let mut found: Vec<&Note> = mr.notes.iter().collect();
        match call.text("order_by").as_deref() {
            Some("updated_at") => found.sort_by_key(|note| (note.updated_at, note.id)),
            _ => found.sort_by_key(|note| (note.created_at, note.id)),
        }
        if call.descending(true) {
            found.reverse();
        }
        let shown = found
            .into_iter()
            .map(|note| note_json(&state, project, mr, note))
            .collect();
        Ok(page(&state.url, &call, shown, Totals::Shown))
    })())
}

fn note_body(call: &Call) -> Result<String, Response> {
    let body = call.required("body")?;
    if body.trim().is_empty() {
        return Err(invalid("note", "can't be blank"));
    }
    Ok(body)
}

/// `POST /projects/:id/merge_requests/:merge_request_iid/notes`.
async fn add_note(
    Held(ctx): Held<Ctx>,
    Path((id, iid)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (mut state, caller) = ctx.enter(&call, &[])?;
        let now = ctx.clock.now();
        let author = caller.signed_in()?;
        let project = readable(&state, &caller, &id)?;
        let (project_id, mr_iid) = (project.id, find(project, &iid)?.iid);
        let body = note_body(&call)?;
        let note = Note {
            id: state.next_id(),
            body,
            author_id: author,
            created_at: now,
            updated_at: now,
            system: false,
        };
        let project = state.project_mut(project_id);
        if let Some(mr) = project
            .merge_requests
            .iter_mut()
            .find(|mr| mr.iid == mr_iid)
        {
            mr.notes.push(note.clone());
            mr.updated_at = now;
        }
        let project = visible(&state, &caller, &id)?;
        Ok(json(
            201,
            note_json(&state, project, find(project, &iid)?, &note),
        ))
    })())
}

fn find_note<'a>(mr: &'a MergeRequest, note_id: &str) -> Result<&'a Note, Response> {
    mr.notes
        .iter()
        .find(|note| note_id.parse() == Ok(note.id))
        .ok_or_else(|| message(404, "404 Not found"))
}

async fn note(
    Held(ctx): Held<Ctx>,
    Path((id, iid, note_id)): Path<(String, String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = readable(&state, &caller, &id)?;
        let mr = find(project, &iid)?;
        let note = find_note(mr, &note_id)?;
        Ok(json(200, note_json(&state, project, mr, note)))
    })())
}

/// `PUT /projects/:id/merge_requests/:merge_request_iid/notes/:note_id`.
/// Only its author may change a comment.
async fn edit_note(
    Held(ctx): Held<Ctx>,
    Path((id, iid, note_id)): Path<(String, String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (mut state, caller) = ctx.enter(&call, &[])?;
        let now = ctx.clock.now();
        let user = caller.signed_in()?;
        let project = readable(&state, &caller, &id)?;
        let mr = find(project, &iid)?;
        let note = find_note(mr, &note_id)?;
        if note.author_id != user {
            return Err(forbidden());
        }
        let body = note_body(&call)?;
        let (project_id, mr_iid, note_id) = (project.id, mr.iid, note.id);
        let project = state.project_mut(project_id);
        let changed = project
            .merge_requests
            .iter_mut()
            .find(|mr| mr.iid == mr_iid)
            .and_then(|mr| mr.notes.iter_mut().find(|note| note.id == note_id))
            .map(|note| {
                note.body = body;
                note.updated_at = now;
                note.clone()
            })
            .ok_or_else(|| message(404, "404 Not found"))?;
        let project = visible(&state, &caller, &id)?;
        Ok(json(
            200,
            note_json(&state, project, find(project, &iid)?, &changed),
        ))
    })())
}

/// `DELETE` of a comment: by its author, or by a Maintainer.
async fn delete_note(
    Held(ctx): Held<Ctx>,
    Path((id, iid, note_id)): Path<(String, String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (mut state, caller) = ctx.enter(&call, &[])?;
        let user = caller.signed_in()?;
        let project = readable(&state, &caller, &id)?;
        let mr = find(project, &iid)?;
        let note = find_note(mr, &note_id)?;
        if note.author_id != user {
            at_least(&state, &caller, project, Role::Maintainer)?;
        }
        let (project_id, mr_iid, note_id) = (project.id, mr.iid, note.id);
        let project = state.project_mut(project_id);
        if let Some(mr) = project
            .merge_requests
            .iter_mut()
            .find(|mr| mr.iid == mr_iid)
        {
            mr.notes.retain(|note| note.id != note_id);
        }
        Ok(no_content())
    })())
}
