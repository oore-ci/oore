//! The instance, its users, its projects and their repositories.

use axum::Router;
use axum::extract::{Path, State as Held};
use axum::response::Response;
use axum::routing::get;
use base64::Engine;
use serde_json::{Value, json};

use super::auth::{Caller, Ctx};
use super::http::{
    Call, Reply, Totals, bad_parameter, done, forbidden, message, not_found, page, set, text,
};
use super::repo::{Repo, Stored, sha256};
use super::state::{Picture, Project, Role, State, Visibility, iso};
use crate::common::json;

pub(crate) fn router(ctx: Ctx) -> Router {
    Router::new()
        .route("/version", get(version))
        .route("/metadata", get(version))
        .route("/user", get(current_user))
        .route("/users", get(users))
        .route("/users/{id}", get(user))
        .route("/groups/{id}", get(group))
        .route("/groups/{id}/avatar", get(group_avatar))
        .route("/projects", get(projects))
        .route("/projects/{id}", get(project))
        .route("/projects/{id}/avatar", get(project_avatar))
        .route("/projects/{id}/repository/branches", get(branches))
        .route("/projects/{id}/repository/branches/{branch}", get(branch))
        .route("/projects/{id}/repository/commits", get(commits))
        .route("/projects/{id}/repository/commits/{sha}", get(commit))
        .route("/projects/{id}/repository/compare", get(compare))
        .route("/projects/{id}/repository/tree", get(tree))
        .route("/projects/{id}/repository/files/{path}", get(file))
        .route("/projects/{id}/repository/files/{path}/raw", get(raw_file))
        .with_state(ctx)
}

/// The project a path names, or 404 when it does not exist or the caller
/// may not know it does: GitLab does not tell the two apart.
pub(crate) fn visible<'a>(
    state: &'a State,
    caller: &Caller,
    id: &str,
) -> Result<&'a Project, Response> {
    state
        .find_project(id)
        .filter(|project| state.can_see(caller.user, project))
        .ok_or_else(|| not_found("Project"))
}

/// Refuses a caller below `role` in the project.
pub(crate) fn at_least(
    state: &State,
    caller: &Caller,
    project: &Project,
    role: Role,
) -> Result<(), Response> {
    if state.project_level(caller.user, project) >= role.level() {
        Ok(())
    } else {
        Err(forbidden())
    }
}

/// Whether the caller may read the code. Anyone who sees a public or an
/// internal project may; a private one needs Reporter, because a Guest
/// reads code only in public and internal projects.
pub(crate) fn may_read_code(
    state: &State,
    caller: &Caller,
    project: &Project,
) -> Result<(), Response> {
    if project.visibility == Visibility::Private {
        at_least(state, caller, project, Role::Reporter)
    } else {
        Ok(())
    }
}

/// `GET /version`, <https://docs.gitlab.com/api/metadata/>.
async fn version(Held(ctx): Held<Ctx>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &["read_user"])?;
        caller.signed_in()?;
        Ok(json(
            200,
            json!({
                "version": state.version,
                "revision": "5f1d0e4a2c9",
                "kas": {
                    "enabled": false,
                    "externalUrl": null,
                    "externalK8sProxyUrl": null,
                    "version": null,
                },
                "enterprise": state.version.ends_with("-ee"),
            }),
        ))
    })())
}

fn full_user(state: &State, id: u64, own: bool) -> Value {
    let mut body = state.user_json(id);
    let Some(user) = state.user(id) else {
        return body;
    };
    body["created_at"] = json!(iso(user.created_at));
    body["bio"] = json!("");
    body["bot"] = json!(user.bot);
    body["public_email"] = json!(user.public_email);
    if own {
        body["email"] = json!(user.email);
        body["commit_email"] = json!(user.email);
        body["two_factor_enabled"] = json!(false);
        body["external"] = json!(false);
        body["can_create_group"] = json!(!user.bot);
        body["can_create_project"] = json!(!user.bot);
        if user.admin {
            body["is_admin"] = json!(true);
        }
    }
    body
}

/// `GET /user`, <https://docs.gitlab.com/api/users/#retrieve-the-current-user>.
async fn current_user(Held(ctx): Held<Ctx>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &["read_user"])?;
        let id = caller.signed_in()?;
        Ok(json(200, full_user(&state, id, true)))
    })())
}

/// `GET /users`, with `username` (exact) and `search`.
async fn users(Held(ctx): Held<Ctx>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, _) = ctx.enter(&call, &["read_user"])?;
        let username = call.text("username");
        let search = call.text("search").map(|text| text.to_lowercase());
        let found = state
            .users
            .iter()
            .filter(|user| {
                username
                    .as_ref()
                    .is_none_or(|name| user.username.eq_ignore_ascii_case(name))
            })
            .filter(|user| {
                search.as_ref().is_none_or(|text| {
                    user.username.to_lowercase().contains(text)
                        || user.name.to_lowercase().contains(text)
                })
            })
            .map(|user| state.user_json(user.id))
            .collect();
        Ok(page(&state.url, &call, found, Totals::Shown))
    })())
}

async fn user(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &["read_user"])?;
        let id = id
            .parse::<u64>()
            .ok()
            .filter(|id| state.user(*id).is_some())
            .ok_or_else(|| not_found("User"))?;
        Ok(json(200, full_user(&state, id, caller.user == Some(id))))
    })())
}

fn picture(picture: Option<&Picture>) -> Reply {
    let picture = picture.ok_or_else(|| not_found("Avatar"))?;
    Ok(text(200, &picture.content_type, picture.bytes.clone()))
}

async fn group(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let group = visible_group(&state, &caller, &id)?;
        Ok(json(200, state.group_json(group)))
    })())
}

fn visible_group<'a>(
    state: &'a State,
    caller: &Caller,
    id: &str,
) -> Result<&'a super::state::Group, Response> {
    state
        .groups
        .iter()
        .find(|group| {
            id.parse() == Ok(group.id) || state.group_path(group.id).eq_ignore_ascii_case(id)
        })
        .filter(|group| {
            group.visibility == Visibility::Public
                || caller.user.is_some_and(|user| {
                    state.group_level(user, group.id) > 0
                        || state.user(user).is_some_and(|user| user.admin)
                        // A member of a project in the group sees the group.
                        || state.projects.iter().any(|project| {
                            project.namespace == super::state::Namespace::Group(group.id)
                                && state.project_level(Some(user), project) > 0
                        })
                })
        })
        .ok_or_else(|| not_found("Group"))
}

/// `GET /groups/:id/avatar`.
async fn group_avatar(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        picture(visible_group(&state, &caller, &id)?.avatar.as_ref())
    })())
}

/// `GET /projects`, <https://docs.gitlab.com/api/projects/#list-all-projects>.
async fn projects(Held(ctx): Held<Ctx>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let membership = call.flag("membership").unwrap_or(false);
        let owned = call.flag("owned").unwrap_or(false);
        let min_level = call.number("min_access_level").unwrap_or(0) as u8;
        let archived = call.flag("archived");
        let visibility = call.text("visibility");
        let terms: Vec<String> = call
            .text("search")
            .map(|search| {
                search
                    .split_whitespace()
                    .map(str::to_lowercase)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let id_after = call.number("id_after");
        let id_before = call.number("id_before");
        let mut found: Vec<&Project> = state
            .projects
            .iter()
            .filter(|project| state.can_see(caller.user, project))
            .filter(|project| {
                let level = state.project_level(caller.user, project);
                (!membership || level > 0)
                    && (!owned || level >= Role::Owner.level())
                    && level >= min_level
            })
            .filter(|project| archived.is_none_or(|archived| project.archived == archived))
            .filter(|project| {
                visibility
                    .as_deref()
                    .is_none_or(|wanted| project.visibility.as_str() == wanted)
            })
            .filter(|project| {
                let haystack = format!(
                    "{} {} {}",
                    project.path,
                    project.name,
                    project.description.as_deref().unwrap_or_default()
                )
                .to_lowercase();
                terms.iter().all(|term| haystack.contains(term))
            })
            .filter(|project| id_after.is_none_or(|after| project.id > after))
            .filter(|project| id_before.is_none_or(|before| project.id < before))
            .collect();

        let order_by = call
            .text("order_by")
            .unwrap_or_else(|| "created_at".to_string());
        match order_by.as_str() {
            "id" => found.sort_by_key(|project| project.id),
            "name" => found.sort_by_key(|project| (project.name.to_lowercase(), project.id)),
            "path" => found.sort_by_key(|project| (project.path.to_lowercase(), project.id)),
            "created_at" => found.sort_by_key(|project| (project.created_at, project.id)),
            "updated_at" | "last_activity_at" => {
                found.sort_by_key(|project| (project.last_activity_at, project.id));
            }
            "star_count" | "similarity" => found.sort_by_key(|project| project.id),
            _ => return Err(bad_parameter("order_by does not have a valid value")),
        }
        if call.descending(true) {
            found.reverse();
        }
        // Without a token only "a limited subset of attributes" comes back.
        let simple = call.flag("simple").unwrap_or(false) || caller.user.is_none();
        let shown = |project: &&Project| state.project_json(project, simple, caller.user);

        if call.text("pagination").as_deref() == Some("keyset") {
            // Keyset pagination: "order_by=id only" for projects.
            if order_by != "id" {
                return Err(message(405, "405 Method Not Allowed"));
            }
            let per_page = call.number("per_page").unwrap_or(20).clamp(1, 100) as usize;
            let shown_now: Vec<&Project> = found.into_iter().take(per_page).collect();
            let last = shown_now.last().map(|project| project.id);
            let mut response = json(200, Value::Array(shown_now.iter().map(shown).collect()));
            // "When the end of the collection is reached [...] the Link
            // header is absent and the resulting array is empty."
            if let Some(last) = last {
                let filter = if call.descending(true) {
                    "id_before"
                } else {
                    "id_after"
                };
                let mut query: Vec<String> = call
                    .query
                    .iter()
                    .filter(|(name, _)| name != "id_after" && name != "id_before")
                    .map(|(name, value)| format!("{name}={}", super::http::encode(value)))
                    .collect();
                query.push(format!("{filter}={last}"));
                let link = format!(
                    "<{}{}?{}>; rel=\"next\"",
                    state.url,
                    call.path,
                    query.join("&")
                );
                set(&mut response, "link", &link);
            }
            return Ok(response);
        }
        let shown: Vec<Value> = found.iter().map(shown).collect();
        Ok(page(&state.url, &call, shown, Totals::Shown))
    })())
}

/// `GET /projects/:id`, where `:id` is a number or a URL-encoded path.
async fn project(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = visible(&state, &caller, &id)?;
        Ok(json(
            200,
            state.project_json(project, caller.user.is_none(), caller.user),
        ))
    })())
}

/// `GET /projects/:id/avatar`.
async fn project_avatar(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        picture(visible(&state, &caller, &id)?.avatar.as_ref())
    })())
}

/// A commit as the commits API gives it,
/// <https://docs.gitlab.com/api/commits/#retrieve-a-commit>.
pub(crate) fn commit_json(state: &State, project: &Project, commit: &Stored) -> Value {
    let at = iso(commit.at);
    json!({
        "id": commit.id,
        "short_id": commit.id[..8],
        "created_at": at,
        "parent_ids": commit.parents,
        "title": commit.title(),
        "message": commit.message,
        "author_name": commit.author_name,
        "author_email": commit.author_email,
        "authored_date": at,
        "committer_name": commit.author_name,
        "committer_email": commit.author_email,
        "committed_date": at,
        "trailers": {},
        "extended_trailers": {},
        "web_url": format!("{}/-/commit/{}", state.project_web_url(project), commit.id),
    })
}

/// The project and the caller's right to read its code.
fn code<'a>(state: &'a State, caller: &Caller, id: &str) -> Result<&'a Project, Response> {
    let project = visible(state, caller, id)?;
    may_read_code(state, caller, project)?;
    Ok(project)
}

fn branch_json(state: &State, project: &Project, name: &str, commit: &Stored) -> Value {
    let default = name == project.default_branch;
    json!({
        "name": name,
        "merged": false,
        "protected": default,
        "default": default,
        "developers_can_push": false,
        "developers_can_merge": false,
        "can_push": true,
        "web_url": format!("{}/-/tree/{name}", state.project_web_url(project)),
        "commit": commit_json(state, project, commit),
    })
}

/// `GET /projects/:id/repository/branches`,
/// <https://docs.gitlab.com/api/branches/>.
async fn branches(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = code(&state, &caller, &id)?;
        let search = call.text("search").unwrap_or_default();
        let found = project
            .repo
            .branches
            .iter()
            .filter(|(name, _)| name.contains(&search))
            .filter_map(|(name, sha)| Some((name, project.repo.get(sha)?)))
            .map(|(name, commit)| branch_json(&state, project, name, commit))
            .collect();
        Ok(page(&state.url, &call, found, Totals::Shown))
    })())
}

async fn branch(
    Held(ctx): Held<Ctx>,
    Path((id, name)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = code(&state, &caller, &id)?;
        let commit = project
            .repo
            .branches
            .get(&name)
            .and_then(|sha| project.repo.get(sha))
            .ok_or_else(|| not_found("Branch"))?;
        Ok(json(200, branch_json(&state, project, &name, commit)))
    })())
}

/// `GET /projects/:id/repository/commits`. The commits API sends no
/// `x-total` and no `x-total-pages`.
async fn commits(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = code(&state, &caller, &id)?;
        let reference = call
            .text("ref_name")
            .unwrap_or_else(|| project.default_branch.clone());
        let found = match project.repo.resolve(&reference, &project.default_branch) {
            Some(head) => project
                .repo
                .log(&head.id)
                .into_iter()
                .map(|commit| commit_json(&state, project, commit))
                .collect(),
            None => Vec::new(),
        };
        Ok(page(&state.url, &call, found, Totals::Hidden))
    })())
}

/// `GET /projects/:id/repository/commits/:sha`, where `:sha` is "the commit
/// hash or name of a repository branch or tag".
async fn commit(
    Held(ctx): Held<Ctx>,
    Path((id, sha)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = code(&state, &caller, &id)?;
        let commit = project
            .repo
            .resolve(&sha, &project.default_branch)
            .ok_or_else(|| not_found("Commit"))?;
        let mut body = commit_json(&state, project, commit);
        let (added, modified, removed) = project.repo.changed(commit);
        if call.flag("stats") != Some(false) {
            // Line counts are not kept. Each changed file counts as one line.
            let additions = added.len() + modified.len();
            let deletions = removed.len() + modified.len();
            body["stats"] = json!({
                "additions": additions,
                "deletions": deletions,
                "total": additions + deletions,
            });
        }
        let pipeline = project
            .pipelines
            .iter()
            .rev()
            .find(|pipeline| pipeline.sha == commit.id);
        let status =
            pipeline.map(|pipeline| super::statuses::pipeline_status(project, pipeline.id));
        body["status"] = json!(status);
        body["last_pipeline"] = match pipeline {
            Some(pipeline) => json!({
                "id": pipeline.id,
                "iid": pipeline.id,
                "project_id": project.id,
                "sha": pipeline.sha,
                "ref": pipeline.git_ref,
                "status": status,
                "source": pipeline.source,
            }),
            None => Value::Null,
        };
        body["project_id"] = json!(project.id);
        Ok(json(200, body))
    })())
}

/// `GET /projects/:id/repository/compare`,
/// <https://docs.gitlab.com/api/repositories/#compare-branches-tags-or-commits>.
async fn compare(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = code(&state, &caller, &id)?;
        let from_name = call.required("from")?;
        let to_name = call.required("to")?;
        let repo = &project.repo;
        // Not documented: the answer for a reference that does not exist.
        let from = repo
            .resolve(&from_name, &project.default_branch)
            .ok_or_else(|| not_found("Ref"))?;
        let to = repo
            .resolve(&to_name, &project.default_branch)
            .ok_or_else(|| not_found("Ref"))?;
        // `straight=true` compares the two directly (`from..to`), the
        // default from where they parted (`from...to`).
        let base = if call.flag("straight").unwrap_or(false) {
            Some(from)
        } else {
            repo.merge_base(&from.id, &to.id)
        };
        let empty = Default::default();
        let base_files = base.map_or(&empty, |base| &*base.files);
        let short = |commit: &Stored| {
            json!({
                "id": commit.id,
                "short_id": commit.id[..8],
                "title": commit.title(),
                "author_name": commit.author_name,
                "author_email": commit.author_email,
                "created_at": iso(commit.at),
            })
        };
        // Not documented: the order of `commits`. GitLab lists the oldest
        // first, and `commit` is the latest of them.
        let between = repo.between(&from.id, &to.id);
        let diffs: Vec<Value> = if state.compare_times_out {
            Vec::new()
        } else {
            Repo::diff(base_files, &to.files)
                .into_iter()
                .map(|diff| {
                    json!({
                        "old_path": diff.old_path,
                        "new_path": diff.new_path,
                        "a_mode": if diff.new_file { "0" } else { "100644" },
                        "b_mode": if diff.deleted_file { "0" } else { "100644" },
                        // The stand-in keeps no line differences.
                        "diff": "",
                        "collapsed": false,
                        "too_large": false,
                        "new_file": diff.new_file,
                        "renamed_file": diff.renamed_file,
                        "deleted_file": diff.deleted_file,
                        "generated_file": null,
                    })
                })
                .collect()
        };
        Ok(json(
            200,
            json!({
                "commit": between.last().map(|commit| short(commit)),
                "commits": between.iter().map(|commit| short(commit)).collect::<Vec<_>>(),
                "diffs": diffs,
                "compare_timeout": state.compare_times_out,
                "compare_same_ref": from_name == to_name,
                "web_url": format!(
                    "{}/-/compare/{}...{}",
                    state.project_web_url(project),
                    from.id,
                    to.id
                ),
            }),
        ))
    })())
}

/// `GET /projects/:id/repository/tree`,
/// <https://docs.gitlab.com/api/repositories/#list-all-repository-trees-in-a-project>.
async fn tree(Held(ctx): Held<Ctx>, Path(id): Path<String>, call: Call) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &[])?;
        let project = code(&state, &caller, &id)?;
        let reference = call
            .text("ref")
            .unwrap_or_else(|| project.default_branch.clone());
        let path = call.text("path").unwrap_or_default();
        let recursive = call.flag("recursive").unwrap_or(false);
        let entries = project
            .repo
            .resolve(&reference, &project.default_branch)
            .and_then(|commit| Repo::tree(&commit.files, &path, recursive));
        let entries = match entries {
            Some(entries) => entries,
            // "GitLab version 17.7 changes the error handling behavior when
            // a requested path is not found [to] 404 Not Found. Previously,
            // the status code was 200 OK", with an empty array.
            None if !state.at_least(17, 7) => Vec::new(),
            None => return Err(not_found("invalid revision or path")),
        };
        let shown = entries
            .into_iter()
            .map(|entry| {
                json!({
                    "id": entry.id,
                    "name": entry.name,
                    "type": if entry.is_tree { "tree" } else { "blob" },
                    "path": entry.path,
                    "mode": if entry.is_tree { "040000" } else { "100644" },
                })
            })
            .collect();
        Ok(page(&state.url, &call, shown, Totals::Shown))
    })())
}

struct Found<'a> {
    commit: &'a Stored,
    blob: &'a super::repo::Blob,
    reference: String,
    last_commit: String,
}

/// The file a request names. The path arrives URL-encoded in one segment.
fn find_file<'a>(
    state: &'a State,
    caller: &Caller,
    id: &str,
    path: &str,
    reference: Option<String>,
) -> Result<Found<'a>, Response> {
    let project = code(state, caller, id)?;
    let reference = reference.unwrap_or_else(|| "HEAD".to_string());
    let commit = project
        .repo
        .resolve(&reference, &project.default_branch)
        .ok_or_else(|| not_found("Commit"))?;
    let blob = commit.files.get(path).ok_or_else(|| not_found("File"))?;
    // The newest commit in this history that changed the file.
    let last_commit = project
        .repo
        .log(&commit.id)
        .into_iter()
        .find(|older| {
            let before = older
                .parents
                .first()
                .and_then(|parent| project.repo.get(parent))
                .and_then(|parent| parent.files.get(path));
            before.map(|blob| &blob.id) != older.files.get(path).map(|blob| &blob.id)
        })
        .map_or_else(|| commit.id.clone(), |older| older.id.clone());
    Ok(Found {
        commit,
        blob,
        reference,
        last_commit,
    })
}

/// The `X-Gitlab-*` headers that describe a file.
fn describe(response: &mut Response, found: &Found<'_>, path: &str) {
    let name = path.rsplit('/').next().unwrap_or_default();
    set(response, "x-gitlab-blob-id", &found.blob.id);
    set(response, "x-gitlab-commit-id", &found.commit.id);
    set(
        response,
        "x-gitlab-content-sha256",
        &sha256(&found.blob.content),
    );
    set(response, "x-gitlab-encoding", "base64");
    set(response, "x-gitlab-file-name", name);
    set(response, "x-gitlab-file-path", path);
    set(response, "x-gitlab-last-commit-id", &found.last_commit);
    set(response, "x-gitlab-ref", &found.reference);
    set(
        response,
        "x-gitlab-size",
        &found.blob.content.len().to_string(),
    );
    set(response, "x-gitlab-execute-filemode", "false");
}

/// `GET` and `HEAD /projects/:id/repository/files/:file_path`,
/// <https://docs.gitlab.com/api/repository_files/>. `ref` is required here.
async fn file(
    Held(ctx): Held<Ctx>,
    Path((id, path)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &["read_repository"])?;
        // The project comes first: a hidden project is 404 whatever else
        // the request lacks.
        visible(&state, &caller, &id)?;
        let reference = call.required("ref")?;
        let found = find_file(&state, &caller, &id, &path, Some(reference))?;
        let content = base64::engine::general_purpose::STANDARD.encode(&*found.blob.content);
        let mut response = json(
            200,
            json!({
                "file_name": path.rsplit('/').next(),
                "file_path": path,
                "size": found.blob.content.len(),
                "encoding": "base64",
                "content": content,
                "content_sha256": sha256(&found.blob.content),
                "ref": found.reference,
                "blob_id": found.blob.id,
                "commit_id": found.commit.id,
                "last_commit_id": found.last_commit,
                "execute_filemode": false,
            }),
        );
        describe(&mut response, &found, &path);
        Ok(response)
    })())
}

/// `GET /projects/:id/repository/files/:file_path/raw`. Here `ref` may be
/// left out: "Default is the HEAD of the project."
async fn raw_file(
    Held(ctx): Held<Ctx>,
    Path((id, path)): Path<(String, String)>,
    call: Call,
) -> Response {
    done((|| -> Reply {
        let (state, caller) = ctx.enter(&call, &["read_repository"])?;
        let found = find_file(&state, &caller, &id, &path, call.text("ref"))?;
        let content_type = if std::str::from_utf8(&found.blob.content).is_ok() {
            "text/plain; charset=utf-8"
        } else {
            "application/octet-stream"
        };
        let mut response = text(200, content_type, found.blob.content.to_vec());
        describe(&mut response, &found, &path);
        Ok(response)
    })())
}
