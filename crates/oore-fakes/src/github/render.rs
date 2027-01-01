//! The JSON GitHub describes its objects with, as the response schemas of
//! <https://github.com/github/rest-api-description> give it. Links to the
//! API point back at the stand-in; links for people point at `github.com`.

use base64::Engine as _;
use serde_json::{Value, json};

use super::git::{self, Change};
use super::{
    AppRecord, Author, CheckRun, Comment, CommitRecord, Installation, Pull, Repo, Selection, State,
    Status, key,
};

const WEB: &str = "https://github.com";

/// `YYYY-MM-DDTHH:MM:SSZ`, the form of every timestamp in the API.
pub(super) fn iso(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .unwrap_or_default()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

fn node_id(kind: &str, id: impl std::fmt::Display) -> String {
    base64::engine::general_purpose::STANDARD.encode(format!("{kind}:{id}"))
}

impl State {
    /// A "simple user": a person, an organization or a bot.
    pub(super) fn user_json(&self, login: &str) -> Value {
        let (id, login, kind) = match self.accounts.get(&key(login)) {
            Some(account) => (account.id, account.login.as_str(), account.kind),
            None => (0, login, "User"),
        };
        self.simple_user(id, login, kind, &format!("{WEB}/{login}"))
    }

    /// The account an app acts as: `<slug>[bot]`.
    pub(super) fn bot_json(&self, app: &AppRecord) -> Value {
        self.simple_user(
            app.id,
            &format!("{}[bot]", app.slug),
            "Bot",
            &format!("{WEB}/apps/{}", app.slug),
        )
    }

    fn simple_user(&self, id: u64, login: &str, kind: &str, html_url: &str) -> Value {
        let api = format!(
            "{}/users/{}",
            self.api,
            login.replace('[', "%5B").replace(']', "%5D")
        );
        json!({
            "login": login,
            "id": id,
            "node_id": node_id(kind, id),
            "avatar_url": format!("https://avatars.githubusercontent.com/u/{id}?v=4"),
            "gravatar_id": "",
            "url": api,
            "html_url": html_url,
            "followers_url": format!("{api}/followers"),
            "following_url": format!("{api}/following{{/other_user}}"),
            "gists_url": format!("{api}/gists{{/gist_id}}"),
            "starred_url": format!("{api}/starred{{/owner}}{{/repo}}"),
            "subscriptions_url": format!("{api}/subscriptions"),
            "organizations_url": format!("{api}/orgs"),
            "repos_url": format!("{api}/repos"),
            "events_url": format!("{api}/events{{/privacy}}"),
            "received_events_url": format!("{api}/received_events"),
            "type": kind,
            "user_view_type": "public",
            "site_admin": false,
        })
    }

    pub(super) fn author_json(&self, author: &Author) -> Value {
        match author {
            Author::User(login) => self.user_json(login),
            Author::App(id) => self
                .apps
                .get(id)
                .map_or(Value::Null, |app| self.bot_json(app)),
        }
    }

    /// An "integration": the app itself.
    pub(super) fn app_json(&self, app: &AppRecord) -> Value {
        json!({
            "id": app.id,
            "client_id": app.client_id,
            "slug": app.slug,
            "node_id": node_id("Integration", app.id),
            "owner": self.user_json(&app.owner),
            "name": app.name,
            "description": app.description,
            "external_url": app.external_url,
            "html_url": format!("{WEB}/apps/{}", app.slug),
            "created_at": iso(app.created_at),
            "updated_at": iso(app.created_at),
            "permissions": app.permissions,
            "events": app.events,
            "installations_count": self
                .installations
                .values()
                .filter(|installation| installation.app_id == app.id)
                .count(),
        })
    }

    pub(super) fn installation_json(&self, installation: &Installation) -> Value {
        let mut account = self.user_json(&installation.account);
        // "account": a simple user, or an enterprise, which has no login.
        if account["type"] == "Enterprise" {
            let slug = &installation.account;
            account = json!({
                "id": account["id"],
                "node_id": account["node_id"],
                "name": slug,
                "slug": slug,
                "description": null,
                "website_url": null,
                "html_url": format!("{WEB}/enterprises/{slug}"),
                "avatar_url": account["avatar_url"],
                "created_at": iso(installation.created_at),
                "updated_at": iso(installation.created_at),
            });
        }
        let enterprise = account.get("slug").is_some();
        let app = self.apps.get(&installation.app_id);
        let settings = if enterprise {
            format!(
                "{WEB}/enterprises/{}/settings/installations/{}",
                installation.account, installation.id
            )
        } else if account["type"] == "Organization" {
            format!(
                "{WEB}/organizations/{}/settings/installations/{}",
                installation.account, installation.id
            )
        } else {
            format!("{WEB}/settings/installations/{}", installation.id)
        };
        json!({
            "id": installation.id,
            "client_id": app.map(|app| app.client_id.as_str()),
            "target_id": account["id"],
            "target_type": if enterprise { "Enterprise".into() } else { account["type"].clone() },
            "account": account,
            "repository_selection": match installation.selection {
                Selection::All => "all",
                Selection::Selected(_) => "selected",
            },
            "access_tokens_url": format!(
                "{}/app/installations/{}/access_tokens",
                self.api, installation.id
            ),
            "repositories_url": format!("{}/installation/repositories", self.api),
            "html_url": settings,
            "app_id": installation.app_id,
            "app_slug": app.map(|app| app.slug.as_str()),
            "permissions": installation.permissions,
            "events": app.map(|app| app.events.clone()).unwrap_or_default(),
            "created_at": iso(installation.created_at),
            "updated_at": iso(installation.updated_at),
            "single_file_name": null,
            "has_multiple_single_files": false,
            "single_file_paths": [],
            "suspended_by": installation
                .suspended_at
                .filter(|_| !enterprise)
                .map(|_| self.user_json(&installation.account)),
            "suspended_at": installation.suspended_at.map(iso),
        })
    }

    pub(super) fn repo_api(&self, repo: &Repo) -> String {
        format!("{}/repos/{}", self.api, repo.full_name())
    }

    pub(super) fn repo_json(&self, repo: &Repo) -> Value {
        let api = self.repo_api(repo);
        let full_name = repo.full_name();
        let web = format!("{WEB}/{full_name}");
        let mut body = json!({
            "id": repo.id,
            "node_id": node_id("Repository", repo.id),
            "name": repo.name,
            "full_name": full_name,
            "owner": self.user_json(&repo.owner),
            "private": repo.private,
            "html_url": web,
            "description": null,
            "fork": false,
            "url": api,
            "git_url": format!("git://github.com/{full_name}.git"),
            "ssh_url": format!("git@github.com:{full_name}.git"),
            "clone_url": format!("{web}.git"),
            "svn_url": web,
            "mirror_url": null,
            "homepage": null,
            "language": null,
            "visibility": if repo.private { "private" } else { "public" },
            "pushed_at": iso(repo.pushed_at),
            "created_at": iso(repo.created_at),
            "updated_at": iso(repo.pushed_at),
            "license": null,
            "allow_forking": true,
            "web_commit_signoff_required": false,
        });
        for (name, value) in [
            ("forks_count", json!(0)),
            ("forks", json!(0)),
            ("stargazers_count", json!(0)),
            ("watchers_count", json!(0)),
            ("watchers", json!(0)),
            ("size", json!(0)),
            ("default_branch", json!(repo.default_branch)),
            (
                "open_issues_count",
                json!(repo.pulls.values().filter(|pull| pull.open).count()),
            ),
            (
                "open_issues",
                json!(repo.pulls.values().filter(|pull| pull.open).count()),
            ),
            ("is_template", json!(false)),
            ("topics", json!([])),
            ("has_issues", json!(true)),
            ("has_projects", json!(true)),
            ("has_wiki", json!(true)),
            ("has_pages", json!(false)),
            ("has_downloads", json!(true)),
            ("has_discussions", json!(false)),
            ("archived", json!(false)),
            ("disabled", json!(false)),
        ] {
            body[name] = value;
        }
        for (name, path) in [
            ("archive_url", "/{archive_format}{/ref}"),
            ("assignees_url", "/assignees{/user}"),
            ("blobs_url", "/git/blobs{/sha}"),
            ("branches_url", "/branches{/branch}"),
            ("collaborators_url", "/collaborators{/collaborator}"),
            ("comments_url", "/comments{/number}"),
            ("commits_url", "/commits{/sha}"),
            ("compare_url", "/compare/{base}...{head}"),
            ("contents_url", "/contents/{+path}"),
            ("contributors_url", "/contributors"),
            ("deployments_url", "/deployments"),
            ("downloads_url", "/downloads"),
            ("events_url", "/events"),
            ("forks_url", "/forks"),
            ("git_commits_url", "/git/commits{/sha}"),
            ("git_refs_url", "/git/refs{/sha}"),
            ("git_tags_url", "/git/tags{/sha}"),
            ("hooks_url", "/hooks"),
            ("issue_comment_url", "/issues/comments{/number}"),
            ("issue_events_url", "/issues/events{/number}"),
            ("issues_url", "/issues{/number}"),
            ("keys_url", "/keys{/key_id}"),
            ("labels_url", "/labels{/name}"),
            ("languages_url", "/languages"),
            ("merges_url", "/merges"),
            ("milestones_url", "/milestones{/number}"),
            (
                "notifications_url",
                "/notifications{?since,all,participating}",
            ),
            ("pulls_url", "/pulls{/number}"),
            ("releases_url", "/releases{/id}"),
            ("stargazers_url", "/stargazers"),
            ("statuses_url", "/statuses/{sha}"),
            ("subscribers_url", "/subscribers"),
            ("subscription_url", "/subscription"),
            ("tags_url", "/tags"),
            ("teams_url", "/teams"),
            ("trees_url", "/git/trees{/sha}"),
        ] {
            body[name] = format!("{api}{path}").into();
        }
        body
    }

    /// A commit, with the files it changed when `with_files`.
    pub(super) fn commit_json(
        &self,
        repo: &Repo,
        commit: &CommitRecord,
        with_files: bool,
    ) -> Value {
        let api = self.repo_api(repo);
        let web = format!("{WEB}/{}", repo.full_name());
        let person = if commit.git_author {
            json!({
                "name": commit.author_name,
                "email": commit.author_email,
                "date": iso(commit.time),
            })
        } else {
            Value::Null
        };
        let user = commit
            .login
            .as_ref()
            .map_or(Value::Null, |login| self.user_json(login));
        let mut body = json!({
            "sha": commit.sha,
            "node_id": node_id("Commit", &commit.sha),
            "commit": {
                "author": person,
                "committer": person,
                "message": commit.message,
                "tree": {
                    "sha": git::tree_sha(&commit.tree, ""),
                    "url": format!("{api}/git/trees/{}", git::tree_sha(&commit.tree, "")),
                },
                "url": format!("{api}/git/commits/{}", commit.sha),
                "comment_count": 0,
                "verification": {
                    "verified": false,
                    "reason": "unsigned",
                    "signature": null,
                    "payload": null,
                    "verified_at": null,
                },
            },
            "url": format!("{api}/commits/{}", commit.sha),
            "html_url": format!("{web}/commit/{}", commit.sha),
            "comments_url": format!("{api}/commits/{}/comments", commit.sha),
            "author": user,
            "committer": user,
            "parents": commit.parents.iter().map(|parent| json!({
                "sha": parent,
                "url": format!("{api}/commits/{parent}"),
                "html_url": format!("{web}/commit/{parent}"),
            })).collect::<Vec<_>>(),
        });
        if with_files {
            let empty = git::Tree::new();
            let before = commit
                .parents
                .first()
                .and_then(|parent| repo.commits.get(parent))
                .map_or(&empty, |parent| &*parent.tree);
            let changes = git::changes(before, &commit.tree);
            let additions: usize = changes.iter().map(|change| change.additions).sum();
            let deletions: usize = changes.iter().map(|change| change.deletions).sum();
            body["stats"] = json!({
                "total": additions + deletions,
                "additions": additions,
                "deletions": deletions,
            });
            body["files"] = changes
                .iter()
                .map(|change| self.change_json(repo, &commit.sha, change))
                .collect();
        }
        body
    }

    /// A "diff entry": one changed file. It has no `patch`: the stand-in
    /// does not make diffs.
    pub(super) fn change_json(&self, repo: &Repo, sha: &str, change: &Change) -> Value {
        let web = format!("{WEB}/{}", repo.full_name());
        let mut body = json!({
            "sha": change.sha,
            "filename": change.filename,
            "status": change.status,
            "additions": change.additions,
            "deletions": change.deletions,
            "changes": change.additions + change.deletions,
            "blob_url": format!("{web}/blob/{sha}/{}", change.filename),
            "raw_url": format!("{web}/raw/{sha}/{}", change.filename),
            "contents_url": format!(
                "{}/contents/{}?ref={sha}",
                self.repo_api(repo),
                change.filename
            ),
        });
        if let Some(previous) = &change.previous_filename {
            body["previous_filename"] = previous.as_str().into();
        }
        body
    }

    pub(super) fn check_run_json(&self, repo: &Repo, run: &CheckRun) -> Value {
        let api = self.repo_api(repo);
        let web = format!("{WEB}/{}", repo.full_name());
        let app = self.apps.get(&run.app_id);
        json!({
            "id": run.id,
            "name": run.name,
            "node_id": node_id("CheckRun", run.id),
            "head_sha": run.head_sha,
            "external_id": run.external_id.as_deref().unwrap_or_default(),
            "url": format!("{api}/check-runs/{}", run.id),
            "html_url": format!("{web}/runs/{}", run.id),
            // "If the integrator does not provide this, then the homepage of
            // the GitHub app is used."
            "details_url": run
                .details_url
                .as_deref()
                .or(app.map(|app| app.external_url.as_str())),
            "status": run.status,
            "conclusion": run.conclusion,
            "started_at": run.started_at.map(iso),
            "completed_at": run.completed_at.map(iso),
            "output": {
                "title": run.output.title,
                "summary": run.output.summary,
                "text": run.output.text,
                "annotations_count": run.output.annotations.len(),
                "annotations_url": format!("{api}/check-runs/{}/annotations", run.id),
            },
            "check_suite": { "id": run.suite },
            "app": app.map(|app| self.app_json(app)),
            "pull_requests": repo
                .pulls
                .values()
                .filter(|pull| pull.open && pull.head_sha == run.head_sha && pull.head_repo == key(&repo.full_name()))
                .map(|pull| json!({
                    "url": format!("{api}/pulls/{}", pull.number),
                    "id": pull.id,
                    "number": pull.number,
                    "head": { "ref": pull.head_ref, "sha": pull.head_sha, "repo": { "id": repo.id, "url": api, "name": repo.name } },
                    "base": { "ref": pull.base_ref, "sha": pull.base_sha, "repo": { "id": repo.id, "url": api, "name": repo.name } },
                }))
                .collect::<Vec<_>>(),
        })
    }

    pub(super) fn status_json(&self, repo: &Repo, status: &Status) -> Value {
        let creator = self.author_json(&status.creator);
        json!({
            "url": format!("{}/statuses/{}", self.repo_api(repo), status.sha),
            "avatar_url": creator["avatar_url"],
            "id": status.id,
            "node_id": node_id("StatusContext", status.id),
            "state": status.state,
            "description": status.description,
            "target_url": status.target_url,
            "context": status.context,
            "created_at": iso(status.created_at),
            "updated_at": iso(status.created_at),
            "creator": creator,
        })
    }

    pub(super) fn comment_json(&self, repo: &Repo, comment: &Comment) -> Value {
        let api = self.repo_api(repo);
        let mut body = json!({
            "id": comment.id,
            "node_id": node_id("IssueComment", comment.id),
            "url": format!("{api}/issues/comments/{}", comment.id),
            "html_url": format!(
                "{WEB}/{}/pull/{}#issuecomment-{}",
                repo.full_name(),
                comment.issue,
                comment.id
            ),
            "body": comment.body,
            "user": self.author_json(&comment.author),
            "created_at": iso(comment.created_at),
            "updated_at": iso(comment.updated_at),
            "issue_url": format!("{api}/issues/{}", comment.issue),
            "author_association": "NONE",
        });
        if let Author::App(id) = &comment.author
            && let Some(app) = self.apps.get(id)
        {
            body["performed_via_github_app"] = self.app_json(app);
        }
        body
    }

    /// A pull request. `whole` adds what only the single-request endpoint
    /// and the webhooks give.
    pub(super) fn pull_json(&self, repo: &Repo, pull: &Pull, whole: bool) -> Value {
        let api = self.repo_api(repo);
        let web = format!("{WEB}/{}/pull/{}", repo.full_name(), pull.number);
        let head_repo = self.repos.get(&pull.head_repo);
        let side = |repo: Option<&Repo>, name: &str, sha: &str| {
            let owner = repo.map(|repo| repo.owner.as_str()).unwrap_or_default();
            json!({
                "label": format!("{owner}:{name}"),
                "ref": name,
                "sha": sha,
                "user": repo.map(|repo| self.user_json(&repo.owner)),
                "repo": repo.map(|repo| self.repo_json(repo)),
            })
        };
        let mut body = json!({
            "url": format!("{api}/pulls/{}", pull.number),
            "id": pull.id,
            "node_id": node_id("PullRequest", pull.id),
            "html_url": web,
            "diff_url": format!("{web}.diff"),
            "patch_url": format!("{web}.patch"),
            "issue_url": format!("{api}/issues/{}", pull.number),
            "commits_url": format!("{api}/pulls/{}/commits", pull.number),
            "review_comments_url": format!("{api}/pulls/{}/comments", pull.number),
            "review_comment_url": format!("{api}/pulls/comments{{/number}}"),
            "comments_url": format!("{api}/issues/{}/comments", pull.number),
            "statuses_url": format!("{api}/statuses/{}", pull.head_sha),
            "number": pull.number,
            "state": if pull.open { "open" } else { "closed" },
            "locked": false,
            "title": pull.title,
            "user": self.user_json(&pull.user),
            "body": pull.body,
            "labels": [],
            "milestone": null,
            "active_lock_reason": null,
            "created_at": iso(pull.created_at),
            "updated_at": iso(pull.updated_at),
            "closed_at": pull.closed_at.map(iso),
            "merged_at": null,
            "merge_commit_sha": null,
            "assignee": null,
            "assignees": [],
            "requested_reviewers": [],
            "requested_teams": [],
            "head": side(head_repo, &pull.head_ref, &pull.head_sha),
            "base": side(Some(repo), &pull.base_ref, &pull.base_sha),
            "author_association": "CONTRIBUTOR",
            "auto_merge": null,
            "draft": pull.draft,
        });
        body["_links"] = json!({
            "self": { "href": format!("{api}/pulls/{}", pull.number) },
            "html": { "href": web },
            "issue": { "href": format!("{api}/issues/{}", pull.number) },
            "comments": { "href": format!("{api}/issues/{}/comments", pull.number) },
            "review_comments": { "href": format!("{api}/pulls/{}/comments", pull.number) },
            "review_comment": { "href": format!("{api}/pulls/comments{{/number}}") },
            "commits": { "href": format!("{api}/pulls/{}/commits", pull.number) },
            "statuses": { "href": format!("{api}/statuses/{}", pull.head_sha) },
        });
        if whole {
            let changes = self.pull_changes(repo, pull);
            body["merged"] = false.into();
            body["mergeable"] = Value::Null;
            body["rebaseable"] = Value::Null;
            body["mergeable_state"] = "unknown".into();
            body["merged_by"] = Value::Null;
            body["comments"] = repo
                .comments
                .values()
                .filter(|comment| comment.issue == pull.number)
                .count()
                .into();
            body["review_comments"] = 0.into();
            body["maintainer_can_modify"] = false.into();
            body["commits"] = head_repo
                .map_or(0, |head| {
                    let base: std::collections::HashSet<String> =
                        git::ancestors(&repo.commits, &pull.base_sha)
                            .into_iter()
                            .collect();
                    git::ancestors(&head.commits, &pull.head_sha)
                        .iter()
                        .filter(|sha| !base.contains(*sha))
                        .count()
                })
                .into();
            body["additions"] = changes
                .iter()
                .map(|change| change.additions)
                .sum::<usize>()
                .into();
            body["deletions"] = changes
                .iter()
                .map(|change| change.deletions)
                .sum::<usize>()
                .into();
            body["changed_files"] = changes.len().into();
        }
        body
    }

    /// What the pull request changes: its head against where it left the
    /// base branch.
    pub(super) fn pull_changes(&self, repo: &Repo, pull: &Pull) -> Vec<Change> {
        let empty = git::Tree::new();
        let head = self
            .repos
            .get(&pull.head_repo)
            .and_then(|head| head.commits.get(&pull.head_sha));
        let Some(head) = head else {
            return Vec::new();
        };
        let start = if pull.head_repo == key(&repo.full_name()) {
            git::merge_base(&repo.commits, &pull.base_sha, &pull.head_sha)
        } else {
            // A fork's history is not followed into the target: the base
            // commit stands in for where the two parted.
            Some(pull.base_sha.clone())
        };
        let before = start
            .and_then(|sha| repo.commits.get(&sha))
            .map_or(&empty, |commit| &*commit.tree);
        git::changes(before, &head.tree)
    }
}
