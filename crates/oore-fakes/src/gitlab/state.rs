//! What the stand-in remembers: users, groups, projects and who may do what.
//!
//! Roles and what they allow follow <https://docs.gitlab.com/user/permissions/>.

use std::collections::HashMap;

use chrono::{DateTime, SecondsFormat};
use serde_json::{Value, json};

use super::auth::{OauthApp, Token};
use super::repo::Repo;

/// A member's role, with the access level the API uses for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Guest = 10,
    Planner = 15,
    Reporter = 20,
    Developer = 30,
    Maintainer = 40,
    Owner = 50,
}

impl Role {
    pub fn level(self) -> u8 {
        self as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Private,
    Internal,
    Public,
}

impl Visibility {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Private => "private",
            Self::Internal => "internal",
            Self::Public => "public",
        }
    }

    /// The number webhook payloads use.
    pub(crate) fn level(self) -> u8 {
        match self {
            Self::Private => 0,
            Self::Internal => 10,
            Self::Public => 20,
        }
    }
}

/// Where a project lives: under a user or under a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Namespace {
    User(u64),
    Group(u64),
}

#[derive(Clone, Debug)]
pub(crate) struct User {
    pub id: u64,
    pub namespace_id: u64,
    pub username: String,
    pub name: String,
    pub email: String,
    /// The email the user shows on their profile. Webhooks redact the email
    /// of a user without one.
    pub public_email: Option<String>,
    pub blocked: bool,
    pub admin: bool,
    /// The user behind a project or group access token.
    pub bot: bool,
    pub created_at: i64,
}

#[derive(Clone, Debug)]
pub(crate) struct Picture {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct Group {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub parent: Option<u64>,
    pub visibility: Visibility,
    pub members: HashMap<u64, Role>,
    pub avatar: Option<Picture>,
}

/// A project webhook, as a test reads it back.
#[derive(Clone, Debug)]
pub struct Hook {
    pub id: u64,
    pub url: String,
    pub name: Option<String>,
    pub description: Option<String>,
    /// The secret GitLab sends in `X-Gitlab-Token`. The API never returns it.
    pub token: Option<String>,
    pub push_events: bool,
    pub push_events_branch_filter: String,
    pub tag_push_events: bool,
    pub merge_requests_events: bool,
    pub note_events: bool,
    pub issues_events: bool,
    pub pipeline_events: bool,
    pub job_events: bool,
    pub releases_events: bool,
    pub enable_ssl_verification: bool,
    pub created_at: i64,
}

impl Hook {
    /// A hook as GitLab creates one when only the URL is given: push events
    /// on, the rest off, certificates verified.
    pub fn new(url: &str) -> Self {
        Self {
            id: 0,
            url: url.to_string(),
            name: None,
            description: None,
            token: None,
            push_events: true,
            push_events_branch_filter: String::new(),
            tag_push_events: false,
            merge_requests_events: false,
            note_events: false,
            issues_events: false,
            pipeline_events: false,
            job_events: false,
            releases_events: false,
            enable_ssl_verification: true,
            created_at: 0,
        }
    }

    pub fn token(mut self, token: &str) -> Self {
        self.token = Some(token.to_string());
        self
    }

    pub fn tag_push_events(mut self) -> Self {
        self.tag_push_events = true;
        self
    }

    pub fn merge_requests_events(mut self) -> Self {
        self.merge_requests_events = true;
        self
    }

    /// Push, tag push and merge request events: what a CI tool asks for.
    pub fn for_ci(url: &str, token: &str) -> Self {
        Self::new(url)
            .token(token)
            .tag_push_events()
            .merge_requests_events()
    }
}

/// One commit status (a job in the `external` stage of a pipeline).
#[derive(Clone, Debug)]
pub struct Status {
    pub id: u64,
    pub sha: String,
    pub name: String,
    /// `pending`, `running`, `success`, `failed`, `canceled` or `skipped`.
    pub state: String,
    pub git_ref: String,
    pub description: Option<String>,
    pub target_url: Option<String>,
    pub coverage: Option<f64>,
    pub pipeline_id: u64,
    pub author_id: u64,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    /// A newer status of the same name replaced this one. GitLab hides it
    /// from the pipeline and lists it only with `all=true`.
    pub retried: bool,
}

#[derive(Clone, Debug)]
pub struct Pipeline {
    pub id: u64,
    pub sha: String,
    pub git_ref: String,
    /// `external` for a pipeline GitLab made to hold commit statuses.
    pub source: String,
}

/// A comment on a merge request.
#[derive(Clone, Debug)]
pub struct Note {
    pub id: u64,
    pub body: String,
    pub author_id: u64,
    pub created_at: i64,
    pub updated_at: i64,
    pub system: bool,
}

#[derive(Clone, Debug)]
pub struct MergeRequest {
    pub id: u64,
    pub iid: u64,
    pub title: String,
    pub description: String,
    /// `opened`, `closed` or `merged`.
    pub state: String,
    pub source_branch: String,
    pub target_branch: String,
    pub source_project_id: u64,
    pub target_project_id: u64,
    pub author_id: u64,
    /// The head of the source branch.
    pub sha: String,
    pub merge_commit_sha: Option<String>,
    pub draft: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub merged_at: Option<i64>,
    pub notes: Vec<Note>,
}

pub(crate) struct Project {
    pub id: u64,
    pub name: String,
    pub path: String,
    pub description: Option<String>,
    pub namespace: Namespace,
    pub visibility: Visibility,
    /// The branch the project is set to use. The API shows it only once the
    /// repository has it.
    pub default_branch: String,
    pub creator: u64,
    pub created_at: i64,
    pub last_activity_at: i64,
    pub archived: bool,
    pub avatar: Option<Picture>,
    pub members: HashMap<u64, Role>,
    pub repo: Repo,
    pub hooks: Vec<Hook>,
    pub merge_requests: Vec<MergeRequest>,
    pub statuses: Vec<Status>,
    pub pipelines: Vec<Pipeline>,
}

/// The requests one caller made in the current minute.
#[derive(Clone, Copy, Default)]
pub(crate) struct Window {
    pub started: i64,
    pub seen: u32,
}

pub(crate) struct State {
    /// `http://127.0.0.1:<port>`.
    pub url: String,
    pub version: String,
    /// "Allow requests to the local network from webhooks and integrations".
    pub allow_local_hooks: bool,
    pub relative_namespace_avatars: bool,
    pub compare_times_out: bool,
    /// Requests each caller may make a minute. `None` is a self-managed
    /// instance's default: no limit.
    pub rate_limit: Option<u32>,
    pub windows: HashMap<String, Window>,
    /// How many of the next commit status posts find an update in progress.
    pub busy_statuses: u32,
    /// Who is signed in to the browser that opens `/oauth/authorize`.
    pub browser_user: Option<u64>,
    /// How long the OAuth access tokens issued from now on live.
    pub oauth_token_life: i64,
    pub last_id: u64,
    pub users: Vec<User>,
    pub groups: Vec<Group>,
    pub projects: Vec<Project>,
    pub tokens: Vec<Token>,
    pub apps: Vec<OauthApp>,
}

/// A time as GitLab writes it: `2016-01-19T09:05:50.355Z`.
pub(crate) fn iso(at: i64) -> String {
    DateTime::from_timestamp(at, 0)
        .unwrap_or_default()
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn iso_opt(at: Option<i64>) -> Value {
    at.map_or(Value::Null, |at| json!(iso(at)))
}

/// `(major, minor)` of a version such as `17.4.2-ee`.
pub(crate) fn version_number(version: &str) -> (u32, u32) {
    let mut parts = version
        .split(|c: char| !c.is_ascii_digit())
        .map(|part| part.parse().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

impl State {
    pub fn new(url: String) -> Self {
        Self {
            url,
            version: "19.7.0-ee".to_string(),
            allow_local_hooks: false,
            relative_namespace_avatars: false,
            compare_times_out: false,
            rate_limit: None,
            windows: HashMap::new(),
            busy_statuses: 0,
            browser_user: None,
            oauth_token_life: super::auth::OAUTH_TOKEN_LIFE_SECS,
            last_id: 0,
            users: Vec::new(),
            groups: Vec::new(),
            projects: Vec::new(),
            tokens: Vec::new(),
            apps: Vec::new(),
        }
    }

    pub fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    pub fn at_least(&self, major: u32, minor: u32) -> bool {
        version_number(&self.version) >= (major, minor)
    }

    pub fn add_user(&mut self, username: &str, admin: bool, bot: bool, now: i64) -> u64 {
        let id = self.next_id();
        let namespace_id = self.next_id();
        let mut name = username.to_string();
        if let Some(first) = name.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        self.users.push(User {
            id,
            namespace_id,
            username: username.to_string(),
            name,
            email: format!("{username}@example.com"),
            public_email: None,
            blocked: false,
            admin,
            bot,
            created_at: now,
        });
        id
    }

    pub fn user(&self, id: u64) -> Option<&User> {
        self.users.iter().find(|user| user.id == id)
    }

    pub fn group(&self, id: u64) -> Option<&Group> {
        self.groups.iter().find(|group| group.id == id)
    }

    pub fn project(&self, id: u64) -> Option<&Project> {
        self.projects.iter().find(|project| project.id == id)
    }

    pub fn project_mut(&mut self, id: u64) -> &mut Project {
        self.projects
            .iter_mut()
            .find(|project| project.id == id)
            .unwrap_or_else(|| panic!("the stand-in has no project {id}"))
    }

    /// `group/subgroup`, from the top.
    pub fn group_path(&self, id: u64) -> String {
        let Some(group) = self.group(id) else {
            return String::new();
        };
        match group.parent {
            Some(parent) => format!("{}/{}", self.group_path(parent), group.path),
            None => group.path.clone(),
        }
    }

    fn group_name(&self, id: u64) -> String {
        let Some(group) = self.group(id) else {
            return String::new();
        };
        match group.parent {
            Some(parent) => format!("{} / {}", self.group_name(parent), group.name),
            None => group.name.clone(),
        }
    }

    pub fn namespace_path(&self, namespace: Namespace) -> String {
        match namespace {
            Namespace::User(id) => self
                .user(id)
                .map(|user| user.username.clone())
                .unwrap_or_default(),
            Namespace::Group(id) => self.group_path(id),
        }
    }

    pub fn full_path(&self, project: &Project) -> String {
        format!(
            "{}/{}",
            self.namespace_path(project.namespace),
            project.path
        )
    }

    /// The project with this numeric ID or full path.
    pub fn find_project(&self, id_or_path: &str) -> Option<&Project> {
        if let Ok(id) = id_or_path.parse::<u64>() {
            return self.project(id);
        }
        self.projects
            .iter()
            .find(|project| self.full_path(project).eq_ignore_ascii_case(id_or_path))
    }

    /// The user's access level in a group: the highest role in it or in a
    /// group above it, because members of a group are members of what is
    /// under it.
    pub fn group_level(&self, user: u64, group: u64) -> u8 {
        let Some(group) = self.group(group) else {
            return 0;
        };
        let own = group.members.get(&user).map_or(0, |role| role.level());
        let inherited = group
            .parent
            .map_or(0, |parent| self.group_level(user, parent));
        own.max(inherited)
    }

    /// The user's access level in a project. `0` for someone who is not a
    /// member.
    pub fn project_level(&self, user: Option<u64>, project: &Project) -> u8 {
        let Some(user) = user.and_then(|id| self.user(id)) else {
            return 0;
        };
        if user.admin {
            return Role::Owner.level();
        }
        let direct = project.members.get(&user.id).map_or(0, |role| role.level());
        let through_namespace = match project.namespace {
            Namespace::User(owner) if owner == user.id => Role::Owner.level(),
            Namespace::User(_) => 0,
            Namespace::Group(group) => self.group_level(user.id, group),
        };
        direct.max(through_namespace)
    }

    /// Whether the caller may know the project exists.
    pub fn can_see(&self, user: Option<u64>, project: &Project) -> bool {
        let open = match project.visibility {
            Visibility::Public => true,
            // A project access token's bot user sees only its own project.
            Visibility::Internal => user
                .and_then(|id| self.user(id))
                .is_some_and(|user| !user.bot),
            Visibility::Private => false,
        };
        open || self.project_level(user, project) > 0
    }

    pub fn user_json(&self, id: u64) -> Value {
        let Some(user) = self.user(id) else {
            return Value::Null;
        };
        json!({
            "id": user.id,
            "username": user.username,
            "name": user.name,
            "state": if user.blocked { "blocked" } else { "active" },
            "locked": false,
            "avatar_url": format!("{}/uploads/-/system/user/avatar/{}/avatar.png", self.url, user.id),
            "web_url": format!("{}/{}", self.url, user.username),
        })
    }

    fn picture_url(&self, kind: &str, id: u64, relative: bool) -> String {
        let path = format!("/uploads/-/system/{kind}/avatar/{id}/avatar.png");
        if relative {
            path
        } else {
            format!("{}{path}", self.url)
        }
    }

    pub fn namespace_json(&self, namespace: Namespace) -> Value {
        match namespace {
            Namespace::User(id) => {
                let Some(user) = self.user(id) else {
                    return Value::Null;
                };
                json!({
                    "id": user.namespace_id,
                    "name": user.name,
                    "path": user.username,
                    "kind": "user",
                    "full_path": user.username,
                    "parent_id": null,
                    "avatar_url": self.user_json(id)["avatar_url"],
                    "web_url": format!("{}/{}", self.url, user.username),
                })
            }
            Namespace::Group(id) => {
                let Some(group) = self.group(id) else {
                    return Value::Null;
                };
                let avatar = group
                    .avatar
                    .as_ref()
                    .map(|_| self.picture_url("group", group.id, self.relative_namespace_avatars));
                json!({
                    "id": group.id,
                    "name": group.name,
                    "path": group.path,
                    "kind": "group",
                    "full_path": self.group_path(id),
                    "parent_id": group.parent,
                    "avatar_url": avatar,
                    "web_url": format!("{}/groups/{}", self.url, self.group_path(id)),
                })
            }
        }
    }

    pub fn group_json(&self, group: &Group) -> Value {
        json!({
            "id": group.id,
            "name": group.name,
            "path": group.path,
            "description": "",
            "visibility": group.visibility.as_str(),
            "avatar_url": group.avatar.as_ref().map(|_| self.picture_url("group", group.id, false)),
            "web_url": format!("{}/groups/{}", self.url, self.group_path(group.id)),
            "full_name": self.group_name(group.id),
            "full_path": self.group_path(group.id),
            "parent_id": group.parent,
        })
    }

    pub fn project_web_url(&self, project: &Project) -> String {
        format!("{}/{}", self.url, self.full_path(project))
    }

    /// A project as `GET /projects` and `GET /projects/:id` give it,
    /// <https://docs.gitlab.com/api/projects/>. `simple` keeps the limited
    /// fields.
    pub fn project_json(&self, project: &Project, simple: bool, user: Option<u64>) -> Value {
        let full_path = self.full_path(project);
        let web_url = self.project_web_url(project);
        let namespace_name = match project.namespace {
            Namespace::User(id) => self
                .user(id)
                .map(|user| user.name.clone())
                .unwrap_or_default(),
            Namespace::Group(id) => self.group_name(id),
        };
        let default_branch = project
            .repo
            .branches
            .contains_key(&project.default_branch)
            .then(|| project.default_branch.clone());
        let host = self.url.split("//").nth(1).unwrap_or_default();
        let api = format!("{}/api/v4/projects/{}", self.url, project.id);
        // Not documented: which fields `simple=true` keeps. The attribute
        // table lists these first, `visibility` among them; older GitLab
        // versions left `visibility` out of the limited fields.
        let mut body = json!({
            "id": project.id,
            "description": project.description,
            "name": project.name,
            "name_with_namespace": format!("{namespace_name} / {}", project.name),
            "path": project.path,
            "path_with_namespace": full_path,
            "created_at": iso(project.created_at),
            "default_branch": default_branch,
            "tag_list": [],
            "topics": [],
            "ssh_url_to_repo": format!("git@{host}:{full_path}.git"),
            "http_url_to_repo": format!("{web_url}.git"),
            "web_url": web_url,
            "readme_url": null,
            "forks_count": 0,
            "avatar_url": project.avatar.as_ref().map(|_| self.picture_url("project", project.id, false)),
            "star_count": 0,
            "last_activity_at": iso(project.last_activity_at),
            "visibility": project.visibility.as_str(),
            "namespace": self.namespace_json(project.namespace),
        });
        if simple {
            return body;
        }
        let level = self.project_level(user, project);
        let direct = user
            .and_then(|id| project.members.get(&id))
            .map(|role| json!({ "access_level": role.level(), "notification_level": 3 }));
        let through_group = match project.namespace {
            Namespace::Group(group) => user
                .map(|id| self.group_level(id, group))
                .filter(|level| *level > 0)
                .map(|level| json!({ "access_level": level, "notification_level": 3 })),
            Namespace::User(_) => None,
        };
        let more = json!({
            "_links": {
                "self": api,
                "issues": format!("{api}/issues"),
                "merge_requests": format!("{api}/merge_requests"),
                "repo_branches": format!("{api}/repository/branches"),
                "labels": format!("{api}/labels"),
                "events": format!("{api}/events"),
                "members": format!("{api}/members"),
                "cluster_agents": format!("{api}/cluster_agents"),
            },
            "packages_enabled": true,
            "empty_repo": project.repo.is_empty(),
            "archived": project.archived,
            "issues_enabled": true,
            "merge_requests_enabled": true,
            "wiki_enabled": true,
            "jobs_enabled": true,
            "snippets_enabled": true,
            "creator_id": project.creator,
            "import_status": "none",
            "open_issues_count": 0,
            "permissions": {
                "project_access": direct,
                "group_access": through_group,
            },
        });
        if let (Some(body), Value::Object(more)) = (body.as_object_mut(), more) {
            body.extend(more);
            if let Namespace::User(owner) = project.namespace {
                body.insert("owner".to_string(), self.user_json(owner));
            }
            // Only Reporter and above see how the project is set up.
            if level < Role::Reporter.level() {
                body.remove("creator_id");
            }
        }
        body
    }
}
