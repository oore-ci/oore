//! The GitHub stand-in: the REST API of `api.github.com` as a GitHub App
//! uses it, and the webhooks GitHub sends back.
//!
//! It follows <https://docs.github.com/en/rest> (and the OpenAPI description
//! at <https://github.com/github/rest-api-description>) and
//! <https://docs.github.com/en/webhooks>. Each group of handlers in
//! [`api`] names its page.
//!
//! A test seeds apps, installations and repositories here, points Oore at
//! [`GitHub::served`], and "pushes" commits with [`GitHub::push`], which
//! changes the stand-in's state and returns the webhooks GitHub would send.

mod api;
mod git;
mod render;
mod webhooks;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Router;
use base64::Engine as _;
use serde_json::Value;

use crate::common::{Clock, Served, Shared, serve};
use crate::keys;

pub use webhooks::{Delivery, Webhook};

/// The rate limit of an installation that is not on Enterprise Cloud, as in
/// <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>.
const INSTALLATION_RATE_LIMIT: u64 = 5000;
/// The same page: requests without credentials, by address.
const ANONYMOUS_RATE_LIMIT: u64 = 60;
/// "The limit for the `tree` array is 100,000 entries".
const TREE_ENTRY_LIMIT: usize = 100_000;

type Permissions = BTreeMap<String, String>;

/// A running GitHub stand-in.
#[derive(Clone)]
pub struct GitHub {
    pub served: Served,
    state: Arc<Mutex<State>>,
}

/// A GitHub App as its owner sees it: what the settings page shows and the
/// key it lets them download.
#[derive(Debug, Clone)]
pub struct App {
    pub id: u64,
    pub slug: String,
    pub client_id: String,
    pub client_secret: String,
    /// `None` for an app without a webhook.
    pub webhook_secret: Option<String>,
    /// PKCS#1 PEM (`BEGIN RSA PRIVATE KEY`), the form GitHub hands out.
    pub private_key: String,
}

/// Which repositories of the account an installation may reach.
#[derive(Debug, Clone)]
pub enum Repos {
    /// Every repository of the account, later ones included.
    All,
    /// Only these, by full name.
    Selected(Vec<String>),
}

/// A commit to push. The files it does not name stay as its parent has them.
#[derive(Debug, Clone)]
pub struct Commit {
    message: String,
    author_name: String,
    author_email: String,
    login: Option<String>,
    sha: Option<String>,
    git_author: bool,
    writes: Vec<(String, Vec<u8>, &'static str)>,
    removes: Vec<String>,
}

impl Commit {
    pub fn new(message: &str) -> Self {
        Self {
            message: message.to_string(),
            author_name: "Mona Lisa".to_string(),
            author_email: "mona@example.com".to_string(),
            login: None,
            sha: None,
            git_author: true,
            writes: Vec::new(),
            removes: Vec::new(),
        }
    }

    /// A commit whose author the REST API does not tell: `commit.author` and
    /// `commit.committer` are null, which the schema of a commit allows
    /// (`nullable-git-user` in the OpenAPI description).
    // Not documented: when GitHub sends null there.
    pub fn without_git_author(mut self) -> Self {
        self.git_author = false;
        self
    }

    /// The name Git gave the commit, for a test that pushes the commits of a
    /// real repository and has them checked out by that name. Without it the
    /// stand-in makes a name up.
    pub fn sha(mut self, sha: &str) -> Self {
        self.sha = Some(sha.to_ascii_lowercase());
        self
    }

    /// Adds the file, or replaces it.
    pub fn write(mut self, path: &str, content: impl AsRef<[u8]>) -> Self {
        self.writes
            .push((clean_path(path), content.as_ref().to_vec(), git::FILE_MODE));
        self
    }

    /// Adds a symbolic link to `target`.
    pub fn symlink(mut self, path: &str, target: &str) -> Self {
        self.writes.push((
            clean_path(path),
            target.as_bytes().to_vec(),
            git::SYMLINK_MODE,
        ));
        self
    }

    /// Removes the file, or every file below the directory.
    pub fn remove(mut self, path: &str) -> Self {
        self.removes.push(clean_path(path));
        self
    }

    /// The name and address Git records for the author.
    pub fn author(mut self, name: &str, email: &str) -> Self {
        self.author_name = name.to_string();
        self.author_email = email.to_string();
        self
    }

    /// The GitHub account the author's address belongs to. Without one, the
    /// commit's `author` is null, as for an address GitHub does not know.
    pub fn login(mut self, login: &str) -> Self {
        self.login = Some(login.to_string());
        self
    }
}

/// What a push did.
#[derive(Debug, Clone)]
pub struct Pushed {
    /// The branch's or tag's new head. All zeros when it was deleted.
    pub sha: String,
    /// What GitHub sends for it, one per app that listens.
    pub webhooks: Vec<Webhook>,
}

/// A pull request to open.
#[derive(Debug, Clone)]
pub struct PullRequest {
    pub title: String,
    pub body: Option<String>,
    /// The branch with the changes.
    pub head: String,
    /// The repository `head` is in, when it is a fork of the target.
    pub head_repo: Option<String>,
    /// The branch the changes go to.
    pub base: String,
    /// The login of who opens it.
    pub user: String,
    pub draft: bool,
}

impl PullRequest {
    pub fn new(title: &str, head: &str, base: &str) -> Self {
        Self {
            title: title.to_string(),
            body: None,
            head: head.to_string(),
            head_repo: None,
            base: base.to_string(),
            user: "octocat".to_string(),
            draft: false,
        }
    }

    pub fn from_fork(mut self, fork: &str) -> Self {
        self.head_repo = Some(fork.to_string());
        self
    }
}

/// A pull request the stand-in opened.
#[derive(Debug, Clone)]
pub struct Opened {
    pub number: u64,
    pub webhooks: Vec<Webhook>,
}

/// An installation the stand-in made.
#[derive(Debug, Clone)]
pub struct Installed {
    pub id: u64,
    pub webhooks: Vec<Webhook>,
}

#[derive(Debug, Clone)]
struct Account {
    id: u64,
    login: String,
    /// `User`, `Organization` or `Enterprise`.
    kind: &'static str,
}

#[derive(Debug, Clone)]
struct AppRecord {
    id: u64,
    slug: String,
    name: String,
    owner: String,
    description: String,
    external_url: String,
    client_id: String,
    client_secret: String,
    webhook_secret: Option<String>,
    webhook_url: Option<String>,
    hook_id: u64,
    permissions: Permissions,
    events: Vec<String>,
    created_at: i64,
    /// The owner deleted the key: GitHub no longer knows its signature.
    key_deleted: bool,
}

#[derive(Debug, Clone)]
enum Selection {
    All,
    Selected(BTreeSet<u64>),
}

#[derive(Debug, Clone)]
struct Installation {
    id: u64,
    app_id: u64,
    account: String,
    selection: Selection,
    permissions: Permissions,
    suspended_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
    rate_limit: u64,
}

#[derive(Debug, Clone)]
struct Token {
    installation: u64,
    expires_at: i64,
    permissions: Permissions,
    /// The repositories the token was narrowed to.
    repos: Option<BTreeSet<u64>>,
}

/// One hour of a caller's requests.
#[derive(Debug, Clone, Copy)]
struct RateWindow {
    used: u64,
    reset_at: i64,
}

#[derive(Debug, Clone)]
struct ManifestCode {
    manifest: Value,
    owner: String,
    expires_at: i64,
}

#[derive(Debug, Clone)]
pub(crate) struct CommitRecord {
    sha: String,
    /// The order commits were made in, for a stable history.
    seq: u64,
    pub(crate) parents: Vec<String>,
    message: String,
    author_name: String,
    author_email: String,
    /// Whether the REST API tells the Git author.
    git_author: bool,
    login: Option<String>,
    time: i64,
    tree: Arc<git::Tree>,
}

/// Who wrote a comment or a status.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Author {
    App(u64),
    User(String),
}

#[derive(Debug, Clone)]
struct Pull {
    id: u64,
    number: u64,
    title: String,
    body: Option<String>,
    open: bool,
    draft: bool,
    /// The key of the repository `head_ref` is in.
    head_repo: String,
    head_ref: String,
    head_sha: String,
    base_ref: String,
    base_sha: String,
    user: String,
    created_at: i64,
    updated_at: i64,
    closed_at: Option<i64>,
}

#[derive(Debug, Clone)]
struct Comment {
    id: u64,
    issue: u64,
    body: String,
    author: Author,
    created_at: i64,
    updated_at: i64,
}

#[derive(Debug, Clone)]
struct Status {
    id: u64,
    sha: String,
    state: String,
    description: Option<String>,
    target_url: Option<String>,
    context: String,
    creator: Author,
    created_at: i64,
}

#[derive(Debug, Clone)]
struct CheckSuite {
    id: u64,
    head_sha: String,
    app_id: u64,
    created_at: i64,
}

#[derive(Debug, Clone, Default)]
struct CheckOutput {
    title: Option<String>,
    summary: Option<String>,
    text: Option<String>,
    annotations: Vec<Value>,
}

#[derive(Debug, Clone)]
struct CheckRun {
    id: u64,
    suite: u64,
    app_id: u64,
    head_sha: String,
    name: String,
    details_url: Option<String>,
    external_id: Option<String>,
    status: String,
    conclusion: Option<String>,
    started_at: Option<i64>,
    completed_at: Option<i64>,
    output: CheckOutput,
}

#[derive(Debug, Clone)]
struct Repo {
    id: u64,
    owner: String,
    name: String,
    private: bool,
    default_branch: String,
    created_at: i64,
    pushed_at: i64,
    branches: BTreeMap<String, String>,
    tags: BTreeMap<String, String>,
    commits: HashMap<String, CommitRecord>,
    pulls: BTreeMap<u64, Pull>,
    comments: BTreeMap<u64, Comment>,
    statuses: Vec<Status>,
    check_suites: Vec<CheckSuite>,
    check_runs: BTreeMap<u64, CheckRun>,
}

impl Repo {
    fn full_name(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// The commit that `reference` names: a full or shortened SHA, a branch
    /// or a tag, also as `heads/<branch>`, `tags/<tag>` or `refs/...`.
    fn resolve(&self, reference: &str) -> Option<&CommitRecord> {
        let named = reference.strip_prefix("refs/").unwrap_or(reference);
        let sha = if let Some(branch) = named.strip_prefix("heads/") {
            self.branches.get(branch)
        } else if let Some(tag) = named.strip_prefix("tags/") {
            self.tags.get(tag)
        } else {
            self.branches
                .get(reference)
                .or_else(|| self.tags.get(reference))
        };
        if let Some(sha) = sha {
            return self.commits.get(sha);
        }
        if let Some(commit) = self.commits.get(reference) {
            return Some(commit);
        }
        // Git takes a shortened name that only one commit starts with.
        let hex = reference.len() >= 7 && reference.bytes().all(|byte| byte.is_ascii_hexdigit());
        let mut matching = self
            .commits
            .values()
            .filter(|commit| hex && commit.sha.starts_with(reference));
        let only = matching.next()?;
        matching.next().is_none().then_some(only)
    }
}

struct State {
    clock: Clock,
    /// The stand-in's own address, for the links in its answers.
    api: String,
    next_id: u64,
    accounts: BTreeMap<String, Account>,
    apps: BTreeMap<u64, AppRecord>,
    codes: HashMap<String, ManifestCode>,
    installations: BTreeMap<u64, Installation>,
    repos: BTreeMap<String, Repo>,
    tokens: HashMap<String, Token>,
    rates: HashMap<String, RateWindow>,
    /// Until when the secondary limit refuses, and the `retry-after` it names.
    secondary: Option<(Option<i64>, Option<u64>)>,
    /// Limits whose time starts at the first request they refuse: the
    /// seconds of each primary one, and whether the secondary one is such.
    rates_from_first_refusal: HashMap<String, i64>,
    secondary_from_first_refusal: bool,
    limits_answer_429: bool,
    tree_limit: usize,
}

fn key(name: &str) -> String {
    name.to_ascii_lowercase()
}

fn clean_path(path: &str) -> String {
    path.trim_matches('/').to_string()
}

fn slug_of(name: &str) -> String {
    let slug: String = name
        .chars()
        .map(|letter| {
            if letter.is_ascii_alphanumeric() {
                letter.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    slug.trim_matches('-').to_string()
}

fn permissions(pairs: &[(&str, &str)]) -> Permissions {
    let mut all: Permissions = pairs
        .iter()
        .map(|(name, level)| (name.to_string(), level.to_string()))
        .collect();
    // Every app can read a repository's metadata.
    all.entry("metadata".to_string())
        .or_insert_with(|| "read".to_string());
    all
}

/// The app's key as GitHub lets its owner download it: PKCS#1, which is what
/// the PKCS#8 file wraps.
fn pkcs1_private_key() -> String {
    fn item(der: &[u8]) -> (&[u8], &[u8]) {
        let (length, header) = match der[1] {
            short if short < 0x80 => (short as usize, 2),
            long => {
                let count = (long & 0x7f) as usize;
                let length = der[2..2 + count]
                    .iter()
                    .fold(0usize, |length, byte| (length << 8) | *byte as usize);
                (length, 2 + count)
            }
        };
        (&der[header..header + length], &der[header + length..])
    }
    let body: String = keys::GITHUB_APP_PRIVATE
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .expect("the fixed key is base64");
    // PrivateKeyInfo ::= SEQUENCE { version, algorithm, privateKey OCTET STRING }
    let (info, _) = item(&der);
    let (_, rest) = item(info);
    let (_, rest) = item(rest);
    let (pkcs1, _) = item(rest);
    let encoded = base64::engine::general_purpose::STANDARD.encode(pkcs1);
    let mut pem = String::from("-----BEGIN RSA PRIVATE KEY-----\n");
    for line in encoded.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        pem.push('\n');
    }
    pem.push_str("-----END RSA PRIVATE KEY-----\n");
    pem
}

impl State {
    fn now(&self) -> i64 {
        self.clock.now()
    }

    fn id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// The account with this login, made as `kind` if GitHub has none.
    fn account(&mut self, login: &str, kind: &'static str) -> Account {
        if let Some(account) = self.accounts.get(&key(login)) {
            return account.clone();
        }
        let account = Account {
            id: self.id(),
            login: login.to_string(),
            kind,
        };
        self.accounts.insert(key(login), account.clone());
        account
    }

    fn repo(&self, full_name: &str) -> &Repo {
        self.repos
            .get(&key(full_name))
            .unwrap_or_else(|| panic!("the stand-in has no repository {full_name}"))
    }

    fn repo_mut(&mut self, full_name: &str) -> &mut Repo {
        self.repos
            .get_mut(&key(full_name))
            .unwrap_or_else(|| panic!("the stand-in has no repository {full_name}"))
    }

    fn add_app(
        &mut self,
        name: &str,
        owner: &str,
        permissions: Permissions,
        events: Vec<String>,
        webhook_url: Option<String>,
        external_url: &str,
    ) -> u64 {
        self.account(owner, "User");
        let id = self.id();
        let hook_id = self.id();
        let app = AppRecord {
            id,
            slug: slug_of(name),
            name: name.to_string(),
            owner: owner.to_string(),
            description: String::new(),
            external_url: external_url.to_string(),
            // Real ones read `Iv23li…`; nothing checks the shape.
            client_id: format!("Iv23standin{id:09}"),
            client_secret: format!("stand-in-client-secret-{id}"),
            webhook_secret: webhook_url
                .is_some()
                .then(|| format!("stand-in-webhook-secret-{id}")),
            webhook_url,
            hook_id,
            permissions,
            events,
            created_at: self.now(),
            key_deleted: false,
        };
        self.apps.insert(id, app);
        id
    }

    fn app_handle(&self, id: u64) -> App {
        let app = &self.apps[&id];
        App {
            id,
            slug: app.slug.clone(),
            client_id: app.client_id.clone(),
            client_secret: app.client_secret.clone(),
            webhook_secret: app.webhook_secret.clone(),
            private_key: pkcs1_private_key(),
        }
    }

    /// Whether the installation may reach the repository at all.
    fn covers(&self, installation: &Installation, repo: &Repo) -> bool {
        match &installation.selection {
            Selection::All => key(&installation.account) == key(&repo.owner),
            Selection::Selected(ids) => ids.contains(&repo.id),
        }
    }

    /// The repositories the installation reaches, oldest first.
    fn repos_of(&self, installation: &Installation) -> Vec<&Repo> {
        let mut repos: Vec<&Repo> = self
            .repos
            .values()
            .filter(|repo| self.covers(installation, repo))
            .collect();
        repos.sort_by_key(|repo| repo.id);
        repos
    }

    fn repo_ids(&self, names: &[String]) -> BTreeSet<u64> {
        names.iter().map(|name| self.repo(name).id).collect()
    }

    /// Adds `commits` on top of `parent` and returns their names, oldest
    /// first.
    fn commit_onto(
        &mut self,
        full_name: &str,
        mut parent: Option<String>,
        commits: Vec<Commit>,
    ) -> Vec<String> {
        let mut made = Vec::new();
        for commit in commits {
            let now = self.now();
            let seq = self.id();
            if let Some(login) = &commit.login {
                self.account(login, "User");
            }
            let repo = self.repo_mut(full_name);
            let mut tree = parent
                .as_ref()
                .map(|sha| (*repo.commits[sha].tree).clone())
                .unwrap_or_default();
            for removed in &commit.removes {
                let below = format!("{removed}/");
                tree.retain(|path, _| path != removed && !path.starts_with(&below));
            }
            for (path, data, mode) in commit.writes {
                tree.insert(path, git::blob(data, mode));
            }
            let sha = commit.sha.unwrap_or_else(|| {
                git::sha1_hex(
                    format!(
                        "commit {} {:?} {} {} {seq}",
                        git::tree_sha(&tree, ""),
                        parent,
                        commit.message,
                        commit.author_email
                    )
                    .as_bytes(),
                )
            });
            repo.commits.insert(
                sha.clone(),
                CommitRecord {
                    sha: sha.clone(),
                    seq,
                    parents: parent.iter().cloned().collect(),
                    message: commit.message,
                    author_name: commit.author_name,
                    author_email: commit.author_email,
                    git_author: commit.git_author,
                    login: commit.login,
                    time: now,
                    tree: Arc::new(tree),
                },
            );
            repo.pushed_at = now;
            parent = Some(sha.clone());
            made.push(sha);
        }
        made
    }

    /// Moves `branch` to the last of `commits` made on top of `parent`, and
    /// brings the pull requests from that branch along.
    fn push_branch(
        &mut self,
        full_name: &str,
        branch: &str,
        parent: Option<String>,
        commits: Vec<Commit>,
        forced: bool,
    ) -> Pushed {
        let before = self.repo(full_name).branches.get(branch).cloned();
        let made = self.commit_onto(full_name, parent.clone(), commits);
        let after = made
            .last()
            .cloned()
            .or(parent)
            .expect("a push needs a commit");
        self.repo_mut(full_name)
            .branches
            .insert(branch.to_string(), after.clone());
        let mut webhooks = self.push_webhooks(
            full_name,
            &format!("refs/heads/{branch}"),
            before.as_deref(),
            Some(&after),
            &made,
            forced,
        );
        webhooks.extend(self.synchronize_pulls(full_name, branch, before.as_deref(), &after));
        Pushed {
            sha: after,
            webhooks,
        }
    }

    /// Updates the open pull requests whose head is `branch` of `full_name`.
    fn synchronize_pulls(
        &mut self,
        full_name: &str,
        branch: &str,
        before: Option<&str>,
        after: &str,
    ) -> Vec<Webhook> {
        let now = self.now();
        let head_repo = key(full_name);
        let mut moved = Vec::new();
        for (target, repo) in &mut self.repos {
            for pull in repo.pulls.values_mut() {
                if pull.open
                    && pull.head_repo == head_repo
                    && pull.head_ref == branch
                    && pull.head_sha != after
                {
                    pull.head_sha = after.to_string();
                    pull.updated_at = now;
                    moved.push((target.clone(), pull.number));
                }
            }
        }
        moved
            .into_iter()
            .flat_map(|(target, number)| {
                self.pull_webhooks(
                    &target,
                    number,
                    "synchronize",
                    Some((before.unwrap_or(git::NO_COMMIT), after)),
                )
            })
            .collect()
    }
}

impl GitHub {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let state = Arc::new(Mutex::new(State {
            clock: shared.clock.clone(),
            api: String::new(),
            next_id: 1000,
            accounts: BTreeMap::new(),
            apps: BTreeMap::new(),
            codes: HashMap::new(),
            installations: BTreeMap::new(),
            repos: BTreeMap::new(),
            tokens: HashMap::new(),
            rates: HashMap::new(),
            secondary: None,
            rates_from_first_refusal: HashMap::new(),
            secondary_from_first_refusal: false,
            limits_answer_429: false,
            tree_limit: TREE_ENTRY_LIMIT,
        }));
        let router = Router::new()
            .fallback(api::handle)
            .with_state(state.clone());
        let served = serve(router, shared).await;
        state.lock().unwrap().api = served.url.clone();
        Self { served, state }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Registers a GitHub App owned by `owner`, with the permissions
    /// (`("checks", "write")`) and webhook events it asks for. With a
    /// `webhook_url` it has a webhook and a secret.
    pub fn create_app(
        &self,
        name: &str,
        owner: &str,
        permissions_asked: &[(&str, &str)],
        events: &[&str],
        webhook_url: Option<&str>,
    ) -> App {
        let mut state = self.state();
        let id = state.add_app(
            name,
            owner,
            permissions(permissions_asked),
            events.iter().map(|event| event.to_string()).collect(),
            webhook_url.map(str::to_string),
            "https://example.com",
        );
        state.app_handle(id)
    }

    /// What happens when `owner` submits `manifest` at
    /// `github.com/settings/apps/new` and GitHub sends them back with `code`:
    /// the code can be traded once, within an hour, at
    /// `POST /app-manifests/{code}/conversions`, which registers the app.
    pub fn prepare_manifest_code(&self, code: &str, manifest: Value, owner: &str) {
        let mut state = self.state();
        let expires_at = state.now() + 3600;
        state.codes.insert(
            code.to_string(),
            ManifestCode {
                manifest,
                owner: owner.to_string(),
                expires_at,
            },
        );
    }

    /// The app with this slug, as its owner sees it.
    pub fn app(&self, slug: &str) -> Option<App> {
        let state = self.state();
        let id = state.apps.values().find(|app| app.slug == slug)?.id;
        Some(state.app_handle(id))
    }

    /// Deletes the app's private key, as its settings page can: GitHub
    /// refuses what is signed with it from now on.
    pub fn delete_app_key(&self, app: u64) {
        if let Some(app) = self.state().apps.get_mut(&app) {
            app.key_deleted = true;
        }
    }

    /// Makes `login` an organization. Accounts the stand-in first hears of
    /// as the owner of a repository or an installation are organizations
    /// already; others are users.
    pub fn organization(&self, login: &str) {
        let mut state = self.state();
        state.account(login, "Organization");
        if let Some(account) = state.accounts.get_mut(&key(login)) {
            account.kind = "Organization";
        }
    }

    /// Makes `slug` an enterprise. An installation on one has an `account`
    /// with a `slug` and a `name` and no `login`, and reaches no repository
    /// of its own.
    pub fn enterprise(&self, slug: &str) {
        let mut state = self.state();
        state.account(slug, "Enterprise");
        if let Some(account) = state.accounts.get_mut(&key(slug)) {
            account.kind = "Enterprise";
        }
    }

    /// Makes `login` a user account.
    pub fn user(&self, login: &str) {
        let mut state = self.state();
        state.account(login, "User");
        if let Some(account) = state.accounts.get_mut(&key(login)) {
            account.kind = "User";
        }
    }

    /// Installs the app on `account` with the permissions the app asks for.
    pub fn install(&self, app: u64, account: &str, repos: Repos) -> Installed {
        let mut state = self.state();
        let now = state.now();
        state.account(account, "Organization");
        let selection = match &repos {
            Repos::All => Selection::All,
            Repos::Selected(names) => Selection::Selected(state.repo_ids(names)),
        };
        let id = state.id();
        let permissions = state.apps[&app].permissions.clone();
        state.installations.insert(
            id,
            Installation {
                id,
                app_id: app,
                account: account.to_string(),
                selection,
                permissions,
                suspended_at: None,
                created_at: now,
                updated_at: now,
                rate_limit: INSTALLATION_RATE_LIMIT,
            },
        );
        let webhooks = state.installation_webhooks(id, "created");
        Installed { id, webhooks }
    }

    /// The account's owner suspends the installation: its tokens stop
    /// working and none are issued.
    pub fn suspend(&self, installation: u64) -> Vec<Webhook> {
        let mut state = self.state();
        let now = state.now();
        if let Some(found) = state.installations.get_mut(&installation) {
            found.suspended_at = Some(now);
            found.updated_at = now;
        }
        state.installation_webhooks(installation, "suspend")
    }

    pub fn unsuspend(&self, installation: u64) -> Vec<Webhook> {
        let mut state = self.state();
        let now = state.now();
        if let Some(found) = state.installations.get_mut(&installation) {
            found.suspended_at = None;
            found.updated_at = now;
        }
        state.installation_webhooks(installation, "unsuspend")
    }

    /// Uninstalls the app from the account.
    pub fn uninstall(&self, installation: u64) -> Vec<Webhook> {
        let mut state = self.state();
        let webhooks = state.installation_webhooks(installation, "deleted");
        state.installations.remove(&installation);
        state
            .tokens
            .retain(|_, token| token.installation != installation);
        webhooks
    }

    /// Sets what the installation may do, as when the account's owner has
    /// not accepted permissions the app asked for later, or has just done so.
    pub fn set_installation_permissions(
        &self,
        installation: u64,
        granted: &[(&str, &str)],
    ) -> Vec<Webhook> {
        let mut state = self.state();
        let now = state.now();
        if let Some(found) = state.installations.get_mut(&installation) {
            found.permissions = permissions(granted);
            found.updated_at = now;
        }
        state.installation_webhooks(installation, "new_permissions_accepted")
    }

    /// Lets the installation reach these repositories too. An installation
    /// on all repositories becomes one on selected ones.
    pub fn add_repos(&self, installation: u64, repos: &[&str]) -> Vec<Webhook> {
        self.change_repos(installation, repos, true)
    }

    pub fn remove_repos(&self, installation: u64, repos: &[&str]) -> Vec<Webhook> {
        self.change_repos(installation, repos, false)
    }

    fn change_repos(&self, installation: u64, repos: &[&str], add: bool) -> Vec<Webhook> {
        let mut state = self.state();
        let names: Vec<String> = repos.iter().map(|name| name.to_string()).collect();
        let changed = state.repo_ids(&names);
        let Some(found) = state.installations.get(&installation).cloned() else {
            return Vec::new();
        };
        let mut selected = match &found.selection {
            Selection::Selected(ids) => ids.clone(),
            Selection::All => state.repos_of(&found).iter().map(|repo| repo.id).collect(),
        };
        if add {
            selected.extend(changed.iter().copied());
        } else {
            selected.retain(|id| !changed.contains(id));
        }
        let now = state.now();
        let found = state
            .installations
            .get_mut(&installation)
            .expect("found above");
        found.selection = Selection::Selected(selected);
        found.updated_at = now;
        state.installation_repositories_webhooks(installation, &names, add)
    }

    /// Adds a repository, `owner/name`, with `main` as its default branch
    /// and no commits yet.
    pub fn create_repo(&self, full_name: &str, private: bool) -> u64 {
        let mut state = self.state();
        let (owner, name) = full_name
            .split_once('/')
            .expect("a repository is named owner/name");
        state.account(owner, "Organization");
        let id = state.id();
        let now = state.now();
        state.repos.insert(
            key(full_name),
            Repo {
                id,
                owner: owner.to_string(),
                name: name.to_string(),
                private,
                default_branch: "main".to_string(),
                created_at: now,
                pushed_at: now,
                branches: BTreeMap::new(),
                tags: BTreeMap::new(),
                commits: HashMap::new(),
                pulls: BTreeMap::new(),
                comments: BTreeMap::new(),
                statuses: Vec::new(),
                check_suites: Vec::new(),
                check_runs: BTreeMap::new(),
            },
        );
        id
    }

    pub fn set_default_branch(&self, repo: &str, branch: &str) {
        self.state().repo_mut(repo).default_branch = branch.to_string();
    }

    pub fn set_private(&self, repo: &str, private: bool) {
        self.state().repo_mut(repo).private = private;
    }

    /// Deletes the repository. Installations no longer list it.
    pub fn delete_repo(&self, repo: &str) {
        let mut state = self.state();
        if let Some(gone) = state.repos.remove(&key(repo)) {
            for installation in state.installations.values_mut() {
                if let Selection::Selected(ids) = &mut installation.selection {
                    ids.remove(&gone.id);
                }
            }
        }
    }

    /// Pushes one commit onto `branch`, which is created if it is new. A new
    /// branch other than the first starts from the default branch.
    pub fn push(&self, repo: &str, branch: &str, commit: Commit) -> Pushed {
        self.push_commits(repo, branch, vec![commit])
    }

    /// Pushes several commits at once, oldest first.
    pub fn push_commits(&self, repo: &str, branch: &str, commits: Vec<Commit>) -> Pushed {
        let mut state = self.state();
        let found = state.repo(repo);
        let parent = found
            .branches
            .get(branch)
            .or_else(|| found.branches.get(&found.default_branch))
            .cloned();
        state.push_branch(repo, branch, parent, commits, false)
    }

    /// Force-pushes: `branch` becomes `commits` on top of the commit `onto`
    /// (or on nothing), whatever it was before.
    pub fn force_push(
        &self,
        repo: &str,
        branch: &str,
        onto: Option<&str>,
        commits: Vec<Commit>,
    ) -> Pushed {
        self.state()
            .push_branch(repo, branch, onto.map(str::to_string), commits, true)
    }

    /// Creates `branch` at the commit that `at` names, with no new commits.
    pub fn create_branch(&self, repo: &str, branch: &str, at: &str) -> Pushed {
        let mut state = self.state();
        let sha = state
            .repo(repo)
            .resolve(at)
            .unwrap_or_else(|| panic!("{repo} has no commit {at}"))
            .sha
            .clone();
        state.push_branch(repo, branch, Some(sha), Vec::new(), false)
    }

    pub fn delete_branch(&self, repo: &str, branch: &str) -> Pushed {
        let mut state = self.state();
        let before = state.repo_mut(repo).branches.remove(branch);
        let webhooks = state.push_webhooks(
            repo,
            &format!("refs/heads/{branch}"),
            before.as_deref(),
            None,
            &[],
            false,
        );
        Pushed {
            sha: git::NO_COMMIT.to_string(),
            webhooks,
        }
    }

    /// Pushes a tag that names the commit `at`.
    pub fn push_tag(&self, repo: &str, tag: &str, at: &str) -> Pushed {
        let mut state = self.state();
        let sha = state
            .repo(repo)
            .resolve(at)
            .unwrap_or_else(|| panic!("{repo} has no commit {at}"))
            .sha
            .clone();
        let before = state
            .repo_mut(repo)
            .tags
            .insert(tag.to_string(), sha.clone());
        let webhooks = state.push_webhooks(
            repo,
            &format!("refs/tags/{tag}"),
            before.as_deref(),
            Some(&sha),
            &[],
            false,
        );
        Pushed { sha, webhooks }
    }

    /// The commit `reference` names in the repository: a branch, a tag or a
    /// SHA.
    pub fn head(&self, repo: &str, reference: &str) -> Option<String> {
        let state = self.state();
        Some(state.repo(repo).resolve(reference)?.sha.clone())
    }

    /// Opens a pull request into `repo`.
    pub fn open_pull(&self, repo: &str, pull: PullRequest) -> Opened {
        let mut state = self.state();
        let now = state.now();
        state.account(&pull.user, "User");
        let head_repo = pull.head_repo.as_deref().unwrap_or(repo);
        let head_sha = state
            .repo(head_repo)
            .branches
            .get(&pull.head)
            .unwrap_or_else(|| panic!("{head_repo} has no branch {}", pull.head))
            .clone();
        let base_sha = state
            .repo(repo)
            .branches
            .get(&pull.base)
            .unwrap_or_else(|| panic!("{repo} has no branch {}", pull.base))
            .clone();
        let head_repo = key(head_repo);
        let id = state.id();
        let target = state.repo_mut(repo);
        // Issues and pull requests share one run of numbers.
        let number = target.pulls.keys().next_back().map_or(1, |last| last + 1);
        target.pulls.insert(
            number,
            Pull {
                id,
                number,
                title: pull.title,
                body: pull.body,
                open: true,
                draft: pull.draft,
                head_repo,
                head_ref: pull.head,
                head_sha,
                base_ref: pull.base,
                base_sha,
                user: pull.user,
                created_at: now,
                updated_at: now,
                closed_at: None,
            },
        );
        let webhooks = state.pull_webhooks(&key(repo), number, "opened", None);
        Opened { number, webhooks }
    }

    pub fn close_pull(&self, repo: &str, number: u64) -> Vec<Webhook> {
        self.set_pull_open(repo, number, false)
    }

    pub fn reopen_pull(&self, repo: &str, number: u64) -> Vec<Webhook> {
        self.set_pull_open(repo, number, true)
    }

    fn set_pull_open(&self, repo: &str, number: u64, open: bool) -> Vec<Webhook> {
        let mut state = self.state();
        let now = state.now();
        let pull = state
            .repo_mut(repo)
            .pulls
            .get_mut(&number)
            .unwrap_or_else(|| panic!("{repo} has no pull request {number}"));
        pull.open = open;
        pull.updated_at = now;
        pull.closed_at = (!open).then_some(now);
        state.pull_webhooks(
            &key(repo),
            number,
            if open { "reopened" } else { "closed" },
            None,
        )
    }

    /// A person comments on the pull request. Returns the comment's id.
    pub fn comment_as(&self, repo: &str, number: u64, login: &str, body: &str) -> u64 {
        let mut state = self.state();
        let now = state.now();
        state.account(login, "User");
        let id = state.id();
        state.repo_mut(repo).comments.insert(
            id,
            Comment {
                id,
                issue: number,
                body: body.to_string(),
                author: Author::User(login.to_string()),
                created_at: now,
                updated_at: now,
            },
        );
        id
    }

    /// Someone deletes the comment on github.com.
    pub fn delete_comment(&self, repo: &str, id: u64) {
        self.state().repo_mut(repo).comments.remove(&id);
    }

    /// Removes the check run, as GitHub itself does to old runs.
    pub fn delete_check_run(&self, repo: &str, id: u64) {
        self.state().repo_mut(repo).check_runs.remove(&id);
    }

    /// The check runs of the commit, oldest first, as the API shows them.
    pub fn check_runs(&self, repo: &str, sha: &str) -> Vec<Value> {
        let state = self.state();
        let found = state.repo(repo);
        found
            .check_runs
            .values()
            .filter(|run| run.head_sha == sha)
            .map(|run| state.check_run_json(found, run))
            .collect()
    }

    /// The commit's statuses, newest first, as the API lists them.
    pub fn statuses(&self, repo: &str, sha: &str) -> Vec<Value> {
        let state = self.state();
        let found = state.repo(repo);
        found
            .statuses
            .iter()
            .rev()
            .filter(|status| status.sha == sha)
            .map(|status| state.status_json(found, status))
            .collect()
    }

    /// The comments on the pull request, oldest first, as the API lists them.
    pub fn comments(&self, repo: &str, number: u64) -> Vec<Value> {
        let state = self.state();
        let found = state.repo(repo);
        found
            .comments
            .values()
            .filter(|comment| comment.issue == number)
            .map(|comment| state.comment_json(found, comment))
            .collect()
    }

    /// Uses up the installation's primary rate limit: GitHub refuses its
    /// requests until `reset_in` from now.
    pub fn exhaust_rate_limit(&self, installation: u64, reset_in: Duration) {
        let mut state = self.state();
        let reset_at = state.now() + reset_in.as_secs() as i64;
        let used = state
            .installations
            .get(&installation)
            .map_or(INSTALLATION_RATE_LIMIT, |found| found.rate_limit);
        state.rates.insert(
            format!("installation:{installation}"),
            RateWindow { used, reset_at },
        );
    }

    /// [`GitHub::exhaust_rate_limit`], but `reset_in` starts at the first
    /// request GitHub refuses. A test that must see a refusal uses this, for
    /// a busy machine can take longer than `reset_in` to send that request.
    pub fn exhaust_rate_limit_from_first_refusal(&self, installation: u64, reset_in: Duration) {
        self.exhaust_rate_limit(installation, Duration::from_secs(3600));
        self.state().rates_from_first_refusal.insert(
            format!("installation:{installation}"),
            reset_in.as_secs() as i64,
        );
    }

    /// Sets the installation's hourly limit, which GitHub raises for large
    /// organizations.
    pub fn set_rate_limit(&self, installation: u64, limit: u64) {
        if let Some(found) = self.state().installations.get_mut(&installation) {
            found.rate_limit = limit;
        }
    }

    /// Trips the secondary rate limit for every caller. With `retry_after`
    /// GitHub names the wait in a `retry-after` header and the limit lifts
    /// after it; without, it lasts until [`GitHub::clear_secondary_limit`].
    pub fn trip_secondary_limit(&self, retry_after: Option<Duration>) {
        let mut state = self.state();
        let seconds = retry_after.map(|wait| wait.as_secs());
        let until = seconds.map(|seconds| state.now() + seconds as i64);
        state.secondary = Some((until, seconds));
    }

    /// [`GitHub::trip_secondary_limit`] with a wait that starts at the first
    /// request GitHub refuses.
    pub fn trip_secondary_limit_from_first_refusal(&self, retry_after: Duration) {
        let mut state = self.state();
        state.secondary = Some((None, Some(retry_after.as_secs())));
        state.secondary_from_first_refusal = true;
    }

    pub fn clear_secondary_limit(&self) {
        self.state().secondary = None;
    }

    /// GitHub answers a request over a rate limit with 403 or with 429. The
    /// stand-in uses 403 until this says otherwise.
    pub fn answer_rate_limits_with_429(&self, yes: bool) {
        self.state().limits_answer_429 = yes;
    }

    /// Makes recursive tree listings with more than `entries` entries come
    /// back cut short and marked `truncated`, as GitHub does over 100,000.
    pub fn truncate_trees_over(&self, entries: usize) {
        self.state().tree_limit = entries;
    }

    /// Signs `payload` as GitHub signs a delivery of `event` with the
    /// webhook's `secret`.
    pub fn webhook(&self, event: &str, payload: Value, secret: &str) -> Delivery {
        Webhook {
            event: event.to_string(),
            payload,
            app_id: 0,
            hook_id: 0,
        }
        .signed(secret)
    }

    /// Sends the webhook to `url`, signed with its app's secret.
    pub async fn deliver(
        &self,
        url: &str,
        webhook: &Webhook,
    ) -> reqwest::Result<reqwest::Response> {
        let secret = self
            .state()
            .apps
            .get(&webhook.app_id)
            .and_then(|app| app.webhook_secret.clone())
            .unwrap_or_default();
        webhook.signed(&secret).send(url).await
    }

    /// The `ping` GitHub sends an app's webhook when the app is registered.
    pub fn ping(&self, app: u64) -> Option<Webhook> {
        self.state().ping_webhook(app)
    }

    /// Someone asks on github.com to run the check again.
    pub fn rerequest_check_run(&self, repo: &str, id: u64) -> Vec<Webhook> {
        self.state()
            .check_run_webhooks(&key(repo), id, "rerequested")
    }
}
