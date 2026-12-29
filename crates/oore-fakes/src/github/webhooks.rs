//! The webhooks GitHub sends, as in
//! <https://docs.github.com/en/webhooks/webhook-events-and-payloads>: the
//! delivery headers, the signature, and the payloads of the events a CI
//! app hears (`push`, `pull_request`, `installation`,
//! `installation_repositories`, `check_suite`, `check_run`, `ping`).

use ring::hmac;
use serde_json::{Value, json};

use super::render::iso;
use super::{AppRecord, CheckSuite, Installation, Repo, State, git, key};

/// One event GitHub has to tell one app about.
#[derive(Debug, Clone)]
pub struct Webhook {
    /// The `X-GitHub-Event` name, such as `push`.
    pub event: String,
    pub payload: Value,
    /// The app whose webhook this goes to.
    pub app_id: u64,
    pub(super) hook_id: u64,
}

/// A webhook as it goes over the wire. Sending it twice is a redelivery:
/// the same `X-GitHub-Delivery` again.
#[derive(Debug, Clone)]
pub struct Delivery {
    /// The `X-GitHub-Delivery` GUID.
    pub id: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Webhook {
    /// The delivery of this webhook, signed with `secret` as in
    /// <https://docs.github.com/en/webhooks/using-webhooks/validating-webhook-deliveries>.
    /// An empty secret is a webhook without one: GitHub sends no signature.
    pub fn signed(&self, secret: &str) -> Delivery {
        let body = serde_json::to_vec(&self.payload).expect("a payload is JSON");
        let id = uuid::Uuid::new_v4().to_string();
        let mut headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            // The part after the slash is a build number of GitHub's.
            (
                "User-Agent".to_string(),
                "GitHub-Hookshot/0a1b2c3".to_string(),
            ),
            ("X-GitHub-Delivery".to_string(), id.clone()),
            ("X-GitHub-Event".to_string(), self.event.clone()),
            ("X-GitHub-Hook-ID".to_string(), self.hook_id.to_string()),
            (
                "X-GitHub-Hook-Installation-Target-ID".to_string(),
                self.app_id.to_string(),
            ),
            (
                "X-GitHub-Hook-Installation-Target-Type".to_string(),
                "integration".to_string(),
            ),
        ];
        if !secret.is_empty() {
            let sign = |algorithm| {
                let key = hmac::Key::new(algorithm, secret.as_bytes());
                hex::encode(hmac::sign(&key, &body))
            };
            headers.push((
                "X-Hub-Signature".to_string(),
                format!("sha1={}", sign(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY)),
            ));
            headers.push((
                "X-Hub-Signature-256".to_string(),
                format!("sha256={}", sign(hmac::HMAC_SHA256)),
            ));
        }
        Delivery { id, headers, body }
    }
}

impl Delivery {
    /// The value of the header, whatever its case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// POSTs the delivery to `url`.
    pub async fn send(&self, url: &str) -> reqwest::Result<reqwest::Response> {
        let mut request = reqwest::Client::new().post(url).body(self.body.clone());
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        request.send().await
    }
}

fn simple_installation(installation: &Installation) -> Value {
    json!({
        "id": installation.id,
        "node_id": base64_node("Installation", installation.id),
    })
}

fn base64_node(kind: &str, id: u64) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(format!("{kind}:{id}"))
}

impl State {
    /// The apps that hear `event` about `repo`, each with the installation
    /// it hears it through. A suspended installation hears nothing, and
    /// neither does an app without a webhook.
    fn listeners(&self, repo: &Repo, event: &str) -> Vec<(&Installation, &AppRecord)> {
        self.installations
            .values()
            .filter(|installation| {
                installation.suspended_at.is_none() && self.covers(installation, repo)
            })
            .filter_map(|installation| Some((installation, self.apps.get(&installation.app_id)?)))
            .filter(|(_, app)| {
                app.webhook_url.is_some() && app.events.iter().any(|subscribed| subscribed == event)
            })
            .collect()
    }

    /// The payload's part every repository event shares.
    fn about_repo(&self, repo: &Repo, installation: &Installation, sender: &str) -> Value {
        let mut payload = json!({
            "repository": self.repo_json(repo),
            "sender": self.user_json(sender),
            "installation": simple_installation(installation),
        });
        let owner = self.user_json(&repo.owner);
        if owner["type"] == "Organization" {
            let api = format!("{}/orgs/{}", self.api, repo.owner);
            payload["organization"] = json!({
                "login": owner["login"],
                "id": owner["id"],
                "node_id": owner["node_id"],
                "url": api,
                "repos_url": format!("{api}/repos"),
                "events_url": format!("{api}/events"),
                "hooks_url": format!("{api}/hooks"),
                "issues_url": format!("{api}/issues"),
                "members_url": format!("{api}/members{{/member}}"),
                "public_members_url": format!("{api}/public_members{{/member}}"),
                "avatar_url": owner["avatar_url"],
                "description": null,
            });
        }
        payload
    }

    fn webhook(&self, event: &str, app: &AppRecord, payload: Value) -> Webhook {
        Webhook {
            event: event.to_string(),
            payload,
            app_id: app.id,
            hook_id: app.hook_id,
        }
    }

    /// The `push` of `git_ref` from `before` to `after` (`None` where the
    /// ref did not exist, or no longer does), with the commits it brought.
    /// A push to a branch also asks every app that may write checks for a
    /// check suite.
    pub(super) fn push_webhooks(
        &mut self,
        full_name: &str,
        git_ref: &str,
        before: Option<&str>,
        after: Option<&str>,
        made: &[String],
        forced: bool,
    ) -> Vec<Webhook> {
        let repo = self.repo(full_name).clone();
        let web = format!("https://github.com/{}", repo.full_name());
        let commit_json = |sha: &String| {
            let commit = &repo.commits[sha];
            let empty = git::Tree::new();
            let parent = commit
                .parents
                .first()
                .and_then(|parent| repo.commits.get(parent))
                .map_or(&empty, |parent| &*parent.tree);
            let changes = git::changes(parent, &commit.tree);
            // A rename reads as one file removed and one added.
            let named = |wanted: &[&str], previous: bool| -> Vec<&str> {
                changes
                    .iter()
                    .filter(|change| wanted.contains(&change.status))
                    .filter_map(|change| {
                        if previous {
                            change.previous_filename.as_deref()
                        } else {
                            Some(change.filename.as_str())
                        }
                    })
                    .collect()
            };
            let mut removed = named(&["removed"], false);
            removed.extend(named(&["renamed"], true));
            let person = json!({
                "name": commit.author_name,
                "email": commit.author_email,
                "username": commit.login,
            });
            json!({
                "id": commit.sha,
                "tree_id": git::tree_sha(&commit.tree, ""),
                "distinct": true,
                "message": commit.message,
                "timestamp": iso(commit.time),
                "url": format!("{web}/commit/{}", commit.sha),
                "author": person,
                "committer": person,
                "added": named(&["added", "renamed"], false),
                "removed": removed,
                "modified": named(&["modified"], false),
            })
        };
        let head = after.and_then(|sha| repo.commits.get(sha));
        let sender = head
            .and_then(|commit| commit.login.clone())
            .unwrap_or_else(|| repo.owner.clone());
        let short = |sha: Option<&str>| sha.unwrap_or(git::NO_COMMIT)[..12].to_string();
        let push = json!({
            "ref": git_ref,
            "before": before.unwrap_or(git::NO_COMMIT),
            "after": after.unwrap_or(git::NO_COMMIT),
            "created": before.is_none(),
            "deleted": after.is_none(),
            "forced": forced,
            "base_ref": null,
            "compare": match (before, after) {
                (Some(_), Some(_)) => format!("{web}/compare/{}...{}", short(before), short(after)),
                (None, Some(_)) => format!("{web}/commit/{}", short(after)),
                _ => format!("{web}/compare/{}...{}", short(before), short(after)),
            },
            // "The array includes a maximum of 2048 commits."
            "commits": made.iter().take(2048).map(commit_json).collect::<Vec<_>>(),
            "head_commit": head.map(|commit| commit_json(&commit.sha)),
            "pusher": {
                "name": sender,
                "email": head.map(|commit| commit.author_email.clone()),
            },
        });
        let mut webhooks: Vec<Webhook> = self
            .listeners(&repo, "push")
            .into_iter()
            .map(|(installation, app)| {
                let mut payload = push.clone();
                merge(&mut payload, self.about_repo(&repo, installation, &sender));
                self.webhook("push", app, payload)
            })
            .collect();
        if let (Some(branch), Some(after)) = (git_ref.strip_prefix("refs/heads/"), after) {
            webhooks.extend(self.check_suite_webhooks(&repo, branch, before, after, &sender));
        }
        webhooks
    }

    /// "By default, GitHub creates a check suite automatically when code is
    /// pushed": a `check_suite` with action `requested` for every app that
    /// may write checks, whether or not it subscribed to the event.
    fn check_suite_webhooks(
        &mut self,
        repo: &Repo,
        branch: &str,
        before: Option<&str>,
        after: &str,
        sender: &str,
    ) -> Vec<Webhook> {
        let asked: Vec<(u64, u64)> = self
            .installations
            .values()
            .filter(|installation| {
                installation.suspended_at.is_none()
                    && self.covers(installation, repo)
                    && installation.permissions.get("checks").map(String::as_str) == Some("write")
            })
            .filter(|installation| {
                self.apps
                    .get(&installation.app_id)
                    .is_some_and(|app| app.webhook_url.is_some())
            })
            .map(|installation| (installation.id, installation.app_id))
            .collect();
        let mut webhooks = Vec::new();
        for (installation, app_id) in asked {
            let suite = self.check_suite(&key(&repo.full_name()), after, app_id);
            let repo = self.repo(&repo.full_name());
            let commit = &repo.commits[after];
            let person = json!({ "name": commit.author_name, "email": commit.author_email });
            let app = &self.apps[&app_id];
            let mut payload = json!({
                "action": "requested",
                "check_suite": {
                    "id": suite.id,
                    "node_id": base64_node("CheckSuite", suite.id),
                    "head_branch": branch,
                    "head_sha": after,
                    "status": "queued",
                    "conclusion": null,
                    "url": format!("{}/check-suites/{}", self.repo_api(repo), suite.id),
                    "before": before.unwrap_or(git::NO_COMMIT),
                    "after": after,
                    "pull_requests": [],
                    "app": self.app_json(app),
                    "created_at": iso(suite.created_at),
                    "updated_at": iso(suite.created_at),
                    "rerequestable": true,
                    "runs_rerequestable": true,
                    "latest_check_runs_count": 0,
                    "check_runs_url": format!(
                        "{}/check-suites/{}/check-runs",
                        self.repo_api(repo),
                        suite.id
                    ),
                    "head_commit": {
                        "id": commit.sha,
                        "tree_id": git::tree_sha(&commit.tree, ""),
                        "message": commit.message,
                        "timestamp": iso(commit.time),
                        "author": person,
                        "committer": person,
                    },
                },
            });
            merge(
                &mut payload,
                self.about_repo(repo, &self.installations[&installation], sender),
            );
            webhooks.push(self.webhook("check_suite", app, payload));
        }
        webhooks
    }

    /// The app's check suite for the commit, made if there is none.
    pub(super) fn check_suite(&mut self, repo: &str, sha: &str, app_id: u64) -> CheckSuite {
        let found = self.repos[repo]
            .check_suites
            .iter()
            .find(|suite| suite.head_sha == sha && suite.app_id == app_id)
            .cloned();
        if let Some(suite) = found {
            return suite;
        }
        let suite = CheckSuite {
            id: self.id(),
            head_sha: sha.to_string(),
            app_id,
            created_at: self.now(),
        };
        self.repos
            .get_mut(repo)
            .expect("looked up above")
            .check_suites
            .push(suite.clone());
        suite
    }

    /// A `pull_request` event. `moved` is the head before and after a
    /// `synchronize`.
    pub(super) fn pull_webhooks(
        &self,
        repo: &str,
        number: u64,
        action: &str,
        moved: Option<(&str, &str)>,
    ) -> Vec<Webhook> {
        let repo = &self.repos[repo];
        let pull = &repo.pulls[&number];
        self.listeners(repo, "pull_request")
            .into_iter()
            .map(|(installation, app)| {
                let mut payload = json!({
                    "action": action,
                    "number": number,
                    "pull_request": self.pull_json(repo, pull, true),
                });
                if let Some((before, after)) = moved {
                    payload["before"] = before.into();
                    payload["after"] = after.into();
                }
                merge(
                    &mut payload,
                    self.about_repo(repo, installation, &pull.user),
                );
                self.webhook("pull_request", app, payload)
            })
            .collect()
    }

    fn short_repos(&self, repos: &[&Repo]) -> Value {
        repos
            .iter()
            .map(|repo| {
                json!({
                    "id": repo.id,
                    "node_id": base64_node("Repository", repo.id),
                    "name": repo.name,
                    "full_name": repo.full_name(),
                    "private": repo.private,
                })
            })
            .collect()
    }

    /// An `installation` event. An app cannot unsubscribe from these, and a
    /// suspended installation still hears of its own suspension.
    pub(super) fn installation_webhooks(&self, id: u64, action: &str) -> Vec<Webhook> {
        let Some(installation) = self.installations.get(&id) else {
            return Vec::new();
        };
        let Some(app) = self
            .apps
            .get(&installation.app_id)
            .filter(|app| app.webhook_url.is_some())
        else {
            return Vec::new();
        };
        let payload = json!({
            "action": action,
            "installation": self.installation_json(installation),
            "repositories": self.short_repos(&self.repos_of(installation)),
            "requester": null,
            "sender": self.user_json(&installation.account),
        });
        vec![self.webhook("installation", app, payload)]
    }

    /// An `installation_repositories` event for the repositories just
    /// `added` or removed.
    pub(super) fn installation_repositories_webhooks(
        &self,
        id: u64,
        names: &[String],
        added: bool,
    ) -> Vec<Webhook> {
        let Some(installation) = self.installations.get(&id) else {
            return Vec::new();
        };
        let Some(app) = self
            .apps
            .get(&installation.app_id)
            .filter(|app| app.webhook_url.is_some())
        else {
            return Vec::new();
        };
        let changed: Vec<&Repo> = names.iter().map(|name| self.repo(name)).collect();
        let changed = self.short_repos(&changed);
        let (now_added, now_removed) = if added {
            (changed, json!([]))
        } else {
            (json!([]), changed)
        };
        let payload = json!({
            "action": if added { "added" } else { "removed" },
            "installation": self.installation_json(installation),
            "repository_selection": "selected",
            "repositories_added": now_added,
            "repositories_removed": now_removed,
            "requester": null,
            "sender": self.user_json(&installation.account),
        });
        vec![self.webhook("installation_repositories", app, payload)]
    }

    pub(super) fn ping_webhook(&self, app_id: u64) -> Option<Webhook> {
        let app = self.apps.get(&app_id)?;
        let url = app.webhook_url.as_ref()?;
        let payload = json!({
            "zen": "Keep it logically awesome.",
            "hook_id": app.hook_id,
            "hook": {
                "type": "App",
                "id": app.hook_id,
                "name": "web",
                "active": true,
                "events": app.events,
                "config": {
                    "content_type": "json",
                    "insecure_ssl": "0",
                    "secret": "********",
                    "url": url,
                },
                "updated_at": iso(app.created_at),
                "created_at": iso(app.created_at),
                "app_id": app.id,
                "deliveries_url": format!("{}/app/hook/deliveries", self.api),
            },
        });
        Some(self.webhook("ping", app, payload))
    }

    /// A `check_run` event, for the app that made the run only.
    pub(super) fn check_run_webhooks(&self, repo: &str, id: u64, action: &str) -> Vec<Webhook> {
        let repo = &self.repos[repo];
        let Some(run) = repo.check_runs.get(&id) else {
            return Vec::new();
        };
        self.installations
            .values()
            .filter(|installation| {
                installation.app_id == run.app_id
                    && installation.suspended_at.is_none()
                    && self.covers(installation, repo)
            })
            .filter_map(|installation| {
                let app = self.apps.get(&run.app_id)?;
                app.webhook_url.as_ref()?;
                let mut payload = json!({
                    "action": action,
                    "check_run": self.check_run_json(repo, run),
                });
                merge(
                    &mut payload,
                    self.about_repo(repo, installation, &repo.owner),
                );
                Some(self.webhook("check_run", app, payload))
            })
            .collect()
    }
}

fn merge(into: &mut Value, from: Value) {
    if let (Some(into), Value::Object(from)) = (into.as_object_mut(), from) {
        into.extend(from);
    }
}
