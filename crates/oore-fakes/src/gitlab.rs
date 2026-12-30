//! The GitLab stand-in: REST API v4 at `<url>/api/v4`, OAuth at
//! `<url>/oauth`, the webhooks GitLab sends, and `git clone` or `git fetch`
//! of `<url>/<group>/<project>.git` (answered by the real `git`).
//!
//! It is a self-managed instance with one administrator, `root`. Oore
//! reaches GitLab at the address saved with the integration, so a test
//! connects Oore to [`GitLab::url`] and nothing else needs to change.
//!
//! Written from <https://docs.gitlab.com/api/rest/> and the pages of each
//! resource, which the handlers name. Where those are silent the code says
//! `Not documented`.
//!
//! ```ignore
//! let gitlab = GitLab::start().await;
//! let ada = gitlab.user("ada");
//! let app = gitlab.project(Namespace::User(ada), "app");
//! let token = gitlab.personal_token(ada, &["api"], None);
//! let pushed = gitlab.push(app, "main", Commit::new("Start").put("README.md", "hi"));
//! gitlab.add_hook(app, Hook::for_ci(&oore_webhook_url, "the-secret"));
//! gitlab.deliver(&pushed.events[0]).await;
//! assert_eq!(gitlab.statuses(app, &pushed.sha)[0].state, "success");
//! ```

mod api;
mod auth;
mod git_http;
mod hooks;
mod http;
mod merge_requests;
mod repo;
mod state;
mod statuses;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use chrono::NaiveDate;
use serde_json::json;

use crate::common::{Served, Shared, serve_on};

pub use hooks::{Delivered, Event};
pub use repo::Commit;
pub use state::{Hook, MergeRequest, Namespace, Note, Pipeline, Role, Status, Visibility};

use auth::{Ctx, Kind, OauthApp, Token};
use repo::{Stored, ZEROS};
use state::{Group, Picture, Project, State};

/// A running GitLab stand-in.
#[derive(Clone)]
pub struct GitLab {
    pub served: Served,
    state: Arc<Mutex<State>>,
}

/// What a push did.
#[derive(Clone, Debug)]
pub struct Pushed {
    /// The branch's new head.
    pub sha: String,
    /// The events GitLab fires: the push first, then an `update` of each
    /// open merge request whose source branch this is.
    pub events: Vec<Event>,
}

/// An OAuth application, as created under a user's or the instance's
/// Applications settings.
#[derive(Clone, Debug)]
pub struct OauthClient {
    pub client_id: String,
    pub client_secret: String,
}

impl GitLab {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind a loopback port for the GitLab stand-in");
        let url = format!(
            "http://{}",
            listener.local_addr().expect("the stand-in's address")
        );
        let mut state = State::new(url);
        // A fresh instance has its administrator.
        state.add_user("root", true, false, shared.clock.now());
        let state = Arc::new(Mutex::new(state));
        let ctx = Ctx {
            clock: shared.clock.clone(),
            state: state.clone(),
        };
        // Not documented: the body for a path the API does not have.
        let unknown = || async { crate::common::json(404, json!({ "error": "404 Not Found" })) };
        let v4 = api::router(ctx.clone())
            .merge(statuses::router(ctx.clone()))
            .merge(merge_requests::router(ctx.clone()))
            .merge(hooks::router(ctx.clone()))
            .fallback(unknown);
        let router = Router::new()
            .nest("/api/v4", v4)
            .merge(auth::router(ctx.clone()))
            // `<group>/<project>.git/...`: Git over HTTPS.
            .merge(
                Router::new()
                    .fallback(git_http::serve)
                    .with_state(ctx.clone()),
            )
            .layer(axum::middleware::from_fn_with_state(ctx, auth::limit_rate));
        Self {
            served: serve_on(listener, router, shared),
            state,
        }
    }

    /// `http://127.0.0.1:<port>`: the host URL to connect Oore to.
    pub fn url(&self) -> &str {
        &self.served.url
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn now(&self) -> i64 {
        self.served.shared.clock.now()
    }

    /// The administrator every instance starts with.
    pub fn root(&self) -> u64 {
        self.lock().users[0].id
    }

    /// Adds a user and returns its ID. The email is
    /// `<username>@example.com`, and private.
    pub fn user(&self, username: &str) -> u64 {
        let now = self.now();
        self.lock().add_user(username, false, false, now)
    }

    /// Blocks the user: every token of theirs is refused from now on.
    pub fn block(&self, user: u64) {
        if let Some(user) = self.lock().users.iter_mut().find(|u| u.id == user) {
            user.blocked = true;
        }
    }

    /// Changes the username, as a user does in their account settings.
    pub fn rename_user(&self, user: u64, username: &str) {
        if let Some(user) = self.lock().users.iter_mut().find(|u| u.id == user) {
            user.username = username.to_string();
        }
    }

    /// Sets the email the user shows publicly, which webhooks then carry.
    pub fn set_public_email(&self, user: u64, email: &str) {
        if let Some(user) = self.lock().users.iter_mut().find(|u| u.id == user) {
            user.public_email = Some(email.to_string());
        }
    }

    /// Adds a private group, under `parent` if given, and returns its ID.
    pub fn group(&self, parent: Option<u64>, path: &str) -> u64 {
        let mut state = self.lock();
        let id = state.next_id();
        state.groups.push(Group {
            id,
            name: path.to_string(),
            path: path.to_string(),
            parent,
            visibility: Visibility::Private,
            members: HashMap::new(),
            avatar: None,
        });
        id
    }

    pub fn add_group_member(&self, group: u64, user: u64, role: Role) {
        if let Some(group) = self.lock().groups.iter_mut().find(|g| g.id == group) {
            group.members.insert(user, role);
        }
    }

    pub fn set_group_avatar(&self, group: u64, content_type: &str, bytes: &[u8]) {
        if let Some(group) = self.lock().groups.iter_mut().find(|g| g.id == group) {
            group.avatar = Some(Picture {
                content_type: content_type.to_string(),
                bytes: bytes.to_vec(),
            });
        }
    }

    /// Adds a private project with an empty repository and `main` as its
    /// default branch, and returns its ID.
    pub fn project(&self, namespace: Namespace, path: &str) -> u64 {
        let now = self.now();
        let mut state = self.lock();
        let id = state.next_id();
        let creator = match namespace {
            Namespace::User(user) => user,
            Namespace::Group(_) => state.users[0].id,
        };
        state.projects.push(Project {
            id,
            name: path.to_string(),
            path: path.to_string(),
            description: None,
            namespace,
            visibility: Visibility::Private,
            default_branch: "main".to_string(),
            creator,
            created_at: now,
            last_activity_at: now,
            archived: false,
            avatar: None,
            members: HashMap::new(),
            repo: Default::default(),
            hooks: Vec::new(),
            merge_requests: Vec::new(),
            statuses: Vec::new(),
            pipelines: Vec::new(),
        });
        id
    }

    pub fn set_visibility(&self, project: u64, visibility: Visibility) {
        self.lock().project_mut(project).visibility = visibility;
    }

    pub fn set_default_branch(&self, project: u64, branch: &str) {
        self.lock().project_mut(project).default_branch = branch.to_string();
    }

    pub fn set_avatar(&self, project: u64, content_type: &str, bytes: &[u8]) {
        self.lock().project_mut(project).avatar = Some(Picture {
            content_type: content_type.to_string(),
            bytes: bytes.to_vec(),
        });
    }

    /// Moves the project to a new path, as a rename in its settings does.
    pub fn rename_project(&self, project: u64, path: &str) {
        let mut state = self.lock();
        let project = state.project_mut(project);
        project.path = path.to_string();
        project.name = path.to_string();
    }

    pub fn delete_project(&self, project: u64) {
        self.lock().projects.retain(|p| p.id != project);
    }

    pub fn add_member(&self, project: u64, user: u64, role: Role) {
        self.lock().project_mut(project).members.insert(user, role);
    }

    pub fn remove_member(&self, project: u64, user: u64) {
        self.lock().project_mut(project).members.remove(&user);
    }

    fn token(
        &self,
        kind: Kind,
        user: u64,
        name: &str,
        scopes: &[&str],
        expires_on: Option<&str>,
    ) -> String {
        let now = self.now();
        let mut state = self.lock();
        let id = state.next_id();
        // A real token starts with `glpat-`. Oore does not look at the
        // shape, and one that looks real would trip secret scanners.
        let secret = format!("stand-in-pat-{id}");
        state.tokens.push(Token {
            id,
            secret: secret.clone(),
            kind,
            user_id: user,
            name: name.to_string(),
            scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
            created_at: now,
            expires_on: expires_on.map(|day| {
                NaiveDate::parse_from_str(day, "%Y-%m-%d").expect("a date like 2027-01-31")
            }),
            expires_at: None,
            revoked: false,
            last_used_at: None,
        });
        secret
    }

    /// Creates a personal access token and returns it. `expires_on` is a
    /// day like `2027-01-31`: the token stops working at midnight UTC as
    /// that day starts.
    pub fn personal_token(&self, user: u64, scopes: &[&str], expires_on: Option<&str>) -> String {
        self.token(Kind::Personal, user, "stand-in token", scopes, expires_on)
    }

    /// Creates a project access token: a token of a new bot user that is a
    /// member of the project with `role`.
    pub fn project_token(
        &self,
        project: u64,
        role: Role,
        scopes: &[&str],
        expires_on: Option<&str>,
    ) -> String {
        let now = self.now();
        let bot = {
            let mut state = self.lock();
            let number = state.last_id + 1;
            let bot = state.add_user(&format!("project_{project}_bot_{number}"), false, true, now);
            state.project_mut(project).members.insert(bot, role);
            bot
        };
        self.token(Kind::Project, bot, "project token", scopes, expires_on)
    }

    /// Creates a group access token: a token of a new bot user that is a
    /// member of the group with `role`.
    pub fn group_token(
        &self,
        group: u64,
        role: Role,
        scopes: &[&str],
        expires_on: Option<&str>,
    ) -> String {
        let now = self.now();
        let bot = {
            let mut state = self.lock();
            let number = state.last_id + 1;
            let bot = state.add_user(&format!("group_{group}_bot_{number}"), false, true, now);
            if let Some(group) = state.groups.iter_mut().find(|g| g.id == group) {
                group.members.insert(bot, role);
            }
            bot
        };
        self.token(Kind::Group, bot, "group token", scopes, expires_on)
    }

    /// Revokes a token of any kind, by its value. For an OAuth access token
    /// its refresh token stops working too, as when the user revokes the
    /// application.
    pub fn revoke(&self, token: &str) {
        for held in &mut self.lock().tokens {
            if held.secret == token {
                held.revoked = true;
            }
        }
    }

    /// Registers an OAuth application that may ask for `scopes`.
    pub fn oauth_app(&self, redirect_uri: &str, scopes: &[&str]) -> OauthClient {
        let mut state = self.lock();
        let id = state.next_id();
        let client = OauthClient {
            client_id: format!("stand-in-app-{id}"),
            client_secret: format!("stand-in-app-secret-{id}"),
        };
        state.apps.push(OauthApp {
            client_id: client.client_id.clone(),
            client_secret: client.client_secret.clone(),
            redirect_uris: vec![redirect_uri.to_string()],
            scopes: scopes.iter().map(|scope| scope.to_string()).collect(),
            codes: Vec::new(),
        });
        client
    }

    /// What happens when `user` opens the `/oauth/authorize` address an
    /// application sent them to and approves: the address their browser
    /// goes to next, with the `code` and the `state`. `Err` is the error
    /// page GitLab shows without sending the browser anywhere.
    pub fn approve(&self, authorize_url: &str, user: u64) -> Result<String, String> {
        let query = authorize_url.split_once('?').map_or("", |(_, query)| query);
        let now = self.now();
        auth::approve(&mut self.lock(), &http::pairs(query), user, now)
    }

    /// Signs `user` in to the browser, so that `GET /oauth/authorize`
    /// answers with the redirect an approval gives. Without a user it
    /// redirects to the sign-in page.
    pub fn sign_in_browser(&self, user: Option<u64>) {
        self.lock().browser_user = user;
    }

    fn pusher(state: &State, user: u64) -> (String, String) {
        state
            .user(user)
            .map(|user| (user.name.clone(), user.email.clone()))
            .unwrap_or_default()
    }

    /// Pushes one commit to the branch as the project's creator. See
    /// [`GitLab::push_as`].
    pub fn push(&self, project: u64, branch: &str, commit: Commit) -> Pushed {
        let creator = self.lock().project_mut(project).creator;
        self.push_as(project, branch, creator, vec![commit])
    }

    /// Pushes the commits, oldest first, on top of the branch. A branch the
    /// repository does not have yet starts from the default branch, or from
    /// nothing in an empty repository.
    pub fn push_as(&self, project: u64, branch: &str, user: u64, commits: Vec<Commit>) -> Pushed {
        let now = self.now();
        let mut state = self.lock();
        let pusher = Self::pusher(&state, user);
        let held = state.project_mut(project);
        let before = held.repo.branches.get(branch).cloned();
        let mut head = before
            .clone()
            .or_else(|| held.repo.branches.get(&held.default_branch).cloned());
        let mut new: Vec<Stored> = Vec::new();
        for commit in &commits {
            let stored = held.repo.commit(
                head.iter().cloned().collect(),
                commit,
                (&pusher.0, &pusher.1),
                now,
            );
            head = Some(stored.id.clone());
            new.push(stored);
        }
        let sha = head.expect("a push needs a commit or an existing branch");
        held.repo.branches.insert(branch.to_string(), sha.clone());
        held.last_activity_at = now;

        let held = state.project(project).expect("the project");
        let mut events = vec![state.push_event(
            held,
            user,
            &format!("refs/heads/{branch}"),
            before.as_deref(),
            Some(&sha),
            &new,
        )];
        // "Merge request events are triggered when [...] a commit is added
        // in the source branch."
        let mut updated = Vec::new();
        for target in &mut state.projects {
            for mr in &mut target.merge_requests {
                if mr.state == "opened"
                    && mr.source_project_id == project
                    && mr.source_branch == branch
                {
                    let oldrev = std::mem::replace(&mut mr.sha, sha.clone());
                    mr.updated_at = now;
                    updated.push((mr.clone(), oldrev));
                }
            }
        }
        for (mr, oldrev) in updated {
            events.extend(state.merge_request_event(&mr, user, "update", Some(&oldrev), now));
        }
        Pushed { sha, events }
    }

    /// Creates a branch at `from` (a branch, tag or SHA) and returns the
    /// push event: no commits, and a `before` of zeros.
    pub fn create_branch(&self, project: u64, branch: &str, from: &str) -> Event {
        let mut state = self.lock();
        let held = state.project_mut(project);
        let sha = held
            .repo
            .resolve(from, &held.default_branch)
            .unwrap_or_else(|| panic!("the stand-in's project {project} has no {from}"))
            .id
            .clone();
        held.repo.branches.insert(branch.to_string(), sha.clone());
        let user = held.creator;
        let held = state.project(project).expect("the project");
        let git_ref = format!("refs/heads/{branch}");
        state.push_event(held, user, &git_ref, None, Some(&sha), &[])
    }

    /// Deletes the branch and returns the push event: an `after` of zeros
    /// and no `checkout_sha`.
    pub fn delete_branch(&self, project: u64, branch: &str) -> Event {
        let mut state = self.lock();
        let held = state.project_mut(project);
        let before = held.repo.branches.remove(branch);
        let user = held.creator;
        let held = state.project(project).expect("the project");
        let git_ref = format!("refs/heads/{branch}");
        state.push_event(held, user, &git_ref, before.as_deref(), None, &[])
    }

    /// Tags `at` (a branch, tag or SHA) and returns the tag push event.
    pub fn tag(&self, project: u64, tag: &str, at: &str) -> Event {
        let mut state = self.lock();
        let held = state.project_mut(project);
        let sha = held
            .repo
            .resolve(at, &held.default_branch)
            .unwrap_or_else(|| panic!("the stand-in's project {project} has no {at}"))
            .id
            .clone();
        held.repo.tags.insert(tag.to_string(), sha.clone());
        let user = held.creator;
        let held = state.project(project).expect("the project");
        state.push_event(
            held,
            user,
            &format!("refs/tags/{tag}"),
            None,
            Some(&sha),
            &[],
        )
    }

    pub fn delete_tag(&self, project: u64, tag: &str) -> Event {
        let mut state = self.lock();
        let held = state.project_mut(project);
        let before = held.repo.tags.remove(tag);
        let user = held.creator;
        let held = state.project(project).expect("the project");
        let git_ref = format!("refs/tags/{tag}");
        state.push_event(held, user, &git_ref, before.as_deref(), None, &[])
    }

    /// Forks the project into the user's namespace and returns the fork.
    pub fn fork(&self, project: u64, user: u64) -> u64 {
        let (path, repo, default_branch) = {
            let mut state = self.lock();
            let held = state.project_mut(project);
            (
                held.path.clone(),
                held.repo.clone(),
                held.default_branch.clone(),
            )
        };
        let fork = self.project(Namespace::User(user), &path);
        let mut state = self.lock();
        let held = state.project_mut(fork);
        held.repo = repo;
        held.default_branch = default_branch;
        fork
    }

    /// Opens a merge request in `project` from `source_branch` to
    /// `target_branch`, as `author`. Returns its `iid` and the `open` event.
    pub fn open_merge_request(
        &self,
        project: u64,
        source_branch: &str,
        target_branch: &str,
        author: u64,
        title: &str,
    ) -> (u64, Event) {
        self.open_merge_request_from(
            project,
            project,
            source_branch,
            target_branch,
            author,
            title,
        )
    }

    /// Opens a merge request in `project` whose source branch is in the
    /// fork `source_project`.
    pub fn open_merge_request_from(
        &self,
        project: u64,
        source_project: u64,
        source_branch: &str,
        target_branch: &str,
        author: u64,
        title: &str,
    ) -> (u64, Event) {
        let now = self.now();
        let mut state = self.lock();
        let sha = state
            .project(source_project)
            .and_then(|source| source.repo.branches.get(source_branch).cloned())
            .unwrap_or_else(|| panic!("the source project has no branch {source_branch}"));
        let id = state.next_id();
        let held = state.project_mut(project);
        let iid = held.merge_requests.len() as u64 + 1;
        let mr = MergeRequest {
            id,
            iid,
            title: title.to_string(),
            description: String::new(),
            state: "opened".to_string(),
            source_branch: source_branch.to_string(),
            target_branch: target_branch.to_string(),
            source_project_id: source_project,
            target_project_id: project,
            author_id: author,
            sha,
            merge_commit_sha: None,
            draft: false,
            created_at: now,
            updated_at: now,
            merged_at: None,
            notes: Vec::new(),
        };
        held.merge_requests.push(mr.clone());
        held.last_activity_at = now;
        let event = state
            .merge_request_event(&mr, author, "open", None, now)
            .expect("the merge request's projects");
        (iid, event)
    }

    fn change_merge_request(
        &self,
        project: u64,
        iid: u64,
        action: &str,
        change: impl FnOnce(&mut MergeRequest),
    ) -> Event {
        let now = self.now();
        let mut state = self.lock();
        let held = state.project_mut(project);
        let user = held.creator;
        let mr = held
            .merge_requests
            .iter_mut()
            .find(|mr| mr.iid == iid)
            .unwrap_or_else(|| panic!("the stand-in's project {project} has no !{iid}"));
        change(mr);
        mr.updated_at = now;
        let mr = mr.clone();
        state
            .merge_request_event(&mr, user, action, None, now)
            .expect("the merge request's projects")
    }

    /// Closes the merge request and returns the `close` event.
    pub fn close_merge_request(&self, project: u64, iid: u64) -> Event {
        self.change_merge_request(project, iid, "close", |mr| mr.state = "closed".to_string())
    }

    /// Reopens the merge request and returns the `reopen` event.
    pub fn reopen_merge_request(&self, project: u64, iid: u64) -> Event {
        self.change_merge_request(project, iid, "reopen", |mr| {
            mr.state = "opened".to_string();
        })
    }

    /// Merges the merge request with a merge commit. Returns the `merge`
    /// event, then the push event of the target branch.
    pub fn merge(&self, project: u64, iid: u64) -> Vec<Event> {
        let now = self.now();
        let (user, target_branch, before, sha, new) = {
            let mut state = self.lock();
            let held = state.project(project).expect("the project");
            let user = held.creator;
            let mr = held
                .merge_requests
                .iter()
                .find(|mr| mr.iid == iid)
                .unwrap_or_else(|| panic!("the stand-in's project {project} has no !{iid}"))
                .clone();
            let before = held
                .repo
                .branches
                .get(&mr.target_branch)
                .cloned()
                .expect("the target branch");
            // A fork's commits come over with the merge.
            let brought: Vec<Stored> = state
                .project(mr.source_project_id)
                .map(|source| {
                    source
                        .repo
                        .between(&before, &mr.sha)
                        .into_iter()
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            let pusher = Self::pusher(&state, user);
            let held = state.project_mut(project);
            for commit in &brought {
                held.repo
                    .commits
                    .entry(commit.id.clone())
                    .or_insert_with(|| commit.clone());
            }
            let message = format!(
                "Merge branch '{}' into '{}'\n\n{}",
                mr.source_branch, mr.target_branch, mr.title
            );
            let merged = held
                .repo
                .merge(&before, &mr.sha, &message, (&pusher.0, &pusher.1), now);
            held.repo
                .branches
                .insert(mr.target_branch.clone(), merged.id.clone());
            let mut new = brought;
            new.push(merged.clone());
            (user, mr.target_branch, before, merged.id, new)
        };
        let merge_event = self.change_merge_request(project, iid, "merge", |mr| {
            mr.state = "merged".to_string();
            mr.merge_commit_sha = Some(sha.clone());
            mr.merged_at = Some(now);
        });
        let state = self.lock();
        let held = state.project(project).expect("the project");
        let push = state.push_event(
            held,
            user,
            &format!("refs/heads/{target_branch}"),
            Some(&before),
            Some(&sha),
            &new,
        );
        vec![merge_event, push]
    }

    /// Adds a webhook as a Maintainer does in the project's settings, and
    /// returns its ID. The instance's rule against local addresses is not
    /// applied here; it is when a hook is made through the API.
    pub fn add_hook(&self, project: u64, mut hook: Hook) -> u64 {
        let now = self.now();
        let mut state = self.lock();
        hook.id = state.next_id();
        hook.created_at = now;
        let id = hook.id;
        state.project_mut(project).hooks.push(hook);
        id
    }

    /// Sends the event to each webhook of its project that asked for such
    /// events, and returns what each receiver answered.
    pub async fn deliver(&self, event: &Event) -> Vec<Delivered> {
        let (hooks, version) = {
            let state = self.lock();
            let hooks: Vec<Hook> = state
                .project(event.project_id)
                .map(|project| {
                    project
                        .hooks
                        .iter()
                        .filter(|hook| event.wanted_by(hook))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            (hooks, state.version.clone())
        };
        let mut delivered = Vec::new();
        for hook in hooks {
            delivered.push(
                hooks::post(
                    self.url(),
                    &version,
                    &hook.url,
                    hook.token.as_deref(),
                    event,
                    Some(hook.id),
                    self.now(),
                )
                .await,
            );
        }
        delivered
    }

    /// Sends each event in turn. See [`GitLab::deliver`].
    pub async fn deliver_all(&self, events: &[Event]) -> Vec<Delivered> {
        let mut delivered = Vec::new();
        for event in events {
            delivered.extend(self.deliver(event).await);
        }
        delivered
    }

    /// Sends the event to an address with a secret token, whether or not
    /// the project has such a webhook.
    pub async fn send(&self, url: &str, token: Option<&str>, event: &Event) -> Delivered {
        let version = self.lock().version.clone();
        hooks::post(self.url(), &version, url, token, event, None, self.now()).await
    }

    /// The instance's version, such as `17.3.2-ee`. Behaviour that the
    /// documents date to a version follows it: the tree API's 404 for a
    /// missing path (17.7), and the `Idempotency-Key` (17.4) and
    /// `webhook-id` (19.0) delivery headers.
    pub fn set_version(&self, version: &str) {
        self.lock().version = version.to_string();
    }

    /// Turns "Allow requests to the local network from webhooks and
    /// integrations" on or off. It is off on a new instance, so the API
    /// refuses a webhook to `127.0.0.1` until a test turns it on.
    pub fn allow_local_hook_urls(&self, allowed: bool) {
        self.lock().allow_local_hooks = allowed;
    }

    /// Limits each caller to this many requests a minute, by the stand-in's
    /// clock. `None`, a self-managed instance's default, lifts the limit.
    pub fn set_rate_limit(&self, per_minute: Option<u32>) {
        let mut state = self.lock();
        state.rate_limit = per_minute;
        state.windows.clear();
    }

    /// Makes the OAuth access tokens issued from now on live this long.
    ///
    /// Not GitLab's behaviour, where they live two hours: a client that
    /// renews by its own clock, from the `expires_in` it was given, cannot
    /// be brought to renew by moving the stand-in's clock. A test shortens
    /// the life instead.
    pub fn set_oauth_token_life(&self, life: std::time::Duration) {
        self.lock().oauth_token_life = life.as_secs() as i64;
    }

    /// Makes the next `times` posts of a commit status find another update
    /// in progress for the SHA and ref, which GitLab answers with 409.
    pub fn status_updates_in_progress(&self, times: u32) {
        self.lock().busy_statuses = times;
    }

    /// Makes comparisons time out: `compare_timeout` is `true` and the
    /// `diffs` are missing.
    pub fn set_compare_timeout(&self, times_out: bool) {
        self.lock().compare_times_out = times_out;
    }

    /// Gives a project's `namespace.avatar_url` as a path without the host.
    /// The documents show a full address; instances are known to send the
    /// path alone.
    pub fn relative_namespace_avatars(&self, relative: bool) {
        self.lock().relative_namespace_avatars = relative;
    }

    /// The ID of the project at `group/subgroup/project`.
    pub fn project_id(&self, full_path: &str) -> Option<u64> {
        self.lock()
            .find_project(full_path)
            .map(|project| project.id)
    }

    /// The commit a branch points at.
    pub fn branch_head(&self, project: u64, branch: &str) -> Option<String> {
        let state = self.lock();
        state.project(project)?.repo.branches.get(branch).cloned()
    }

    /// Every status ever posted for the commit, oldest first, replaced ones
    /// included (see [`Status::retried`]).
    pub fn statuses(&self, project: u64, sha: &str) -> Vec<Status> {
        let state = self.lock();
        state
            .project(project)
            .map(|project| {
                project
                    .statuses
                    .iter()
                    .filter(|status| status.sha == sha)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The statuses GitLab shows for the commit: the latest of each name.
    pub fn latest_statuses(&self, project: u64, sha: &str) -> Vec<Status> {
        let mut statuses = self.statuses(project, sha);
        statuses.retain(|status| !status.retried);
        statuses
    }

    pub fn pipelines(&self, project: u64) -> Vec<Pipeline> {
        let state = self.lock();
        state
            .project(project)
            .map(|project| project.pipelines.clone())
            .unwrap_or_default()
    }

    pub fn merge_request(&self, project: u64, iid: u64) -> Option<MergeRequest> {
        let state = self.lock();
        state
            .project(project)?
            .merge_requests
            .iter()
            .find(|mr| mr.iid == iid)
            .cloned()
    }

    /// The comments on a merge request, oldest first.
    pub fn notes(&self, project: u64, iid: u64) -> Vec<Note> {
        self.merge_request(project, iid)
            .map(|mr| mr.notes)
            .unwrap_or_default()
    }

    /// The project's webhooks, secrets included.
    pub fn hooks(&self, project: u64) -> Vec<Hook> {
        let state = self.lock();
        state
            .project(project)
            .map(|project| project.hooks.clone())
            .unwrap_or_default()
    }

    /// The all-zero SHA GitLab uses for "no commit".
    pub const ZEROS: &'static str = ZEROS;
}
