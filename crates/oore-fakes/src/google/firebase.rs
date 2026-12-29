//! The Firebase Management API, v1beta1, as in
//! <https://firebase.google.com/docs/reference/firebase-management/rest> and
//! its discovery document
//! <https://firebase.googleapis.com/$discovery/rest?version=v1beta1>: the
//! Firebase projects a caller can see and the apps registered in them.
//!
//! It also keeps what Crashlytics needs of a project: who has which role in
//! it, and which APIs are switched on in the Google Cloud project a service
//! account belongs to.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};

use super::oauth::{Accounts, CLOUD_PLATFORM_SCOPE, Caller};
use crate::common::{Shared, json};

/// The name Google Cloud knows this API by.
pub const SERVICE: &str = "firebase.googleapis.com";
const TITLE: &str = "Firebase Management API";
pub const FIREBASE_SCOPE: &str = "https://www.googleapis.com/auth/firebase";
/// The scopes the discovery document lists for every read.
const READ_SCOPES: [&str; 4] = [
    CLOUD_PLATFORM_SCOPE,
    "https://www.googleapis.com/auth/cloud-platform.read-only",
    FIREBASE_SCOPE,
    "https://www.googleapis.com/auth/firebase.readonly",
];
/// Not documented: "the server will impose its own limit" on a page, and
/// does not say which. A test sets a small one with
/// [`Firebase::set_page_limit`].
const PAGE_LIMIT: usize = 100;
/// Parameters every Google API takes, whatever the method.
pub(crate) const SYSTEM_PARAMETERS: [&str; 11] = [
    "alt",
    "fields",
    "key",
    "prettyPrint",
    "quotaUser",
    "callback",
    "access_token",
    "oauth_token",
    "upload_protocol",
    "uploadType",
    "$.xgafv",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Android,
    Ios,
    Web,
}

impl Platform {
    /// The value of `FirebaseAppInfo.platform`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Android => "ANDROID",
            Self::Ios => "IOS",
            Self::Web => "WEB",
        }
    }

    /// The collection its apps are in, as in `projects/p/androidApps/1:…`.
    fn collection(self) -> &'static str {
        match self {
            Self::Android => "androidApps",
            Self::Ios => "iosApps",
            Self::Web => "webApps",
        }
    }
}

/// A predefined role, as in
/// <https://firebase.google.com/docs/projects/iam/roles-predefined-product>.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// `roles/firebase.viewer`: reads every Firebase product.
    FirebaseViewer,
    /// `roles/firebasecrashlytics.viewer`.
    CrashlyticsViewer,
    /// `roles/firebasecrashlytics.admin`: also closes issues and writes notes.
    CrashlyticsAdmin,
}

impl Role {
    /// Every predefined Firebase role carries the permissions to see the
    /// project and its apps
    /// (<https://firebase.google.com/docs/projects/iam/permissions>, "Required
    /// permissions included in all roles").
    fn allows(self, permission: &str) -> bool {
        const ALL_ROLES: [&str; 3] = [
            "firebase.projects.get",
            "firebase.clients.get",
            "firebase.clients.list",
        ];
        const CRASHLYTICS_READS: [&str; 5] = [
            "firebasecrashlytics.config.get",
            "firebasecrashlytics.data.get",
            "firebasecrashlytics.issues.get",
            "firebasecrashlytics.issues.list",
            "firebasecrashlytics.sessions.get",
        ];
        const CRASHLYTICS_WRITES: [&str; 2] = [
            "firebasecrashlytics.config.update",
            "firebasecrashlytics.issues.update",
        ];
        ALL_ROLES.contains(&permission)
            || CRASHLYTICS_READS.contains(&permission)
            || (self == Self::CrashlyticsAdmin && CRASHLYTICS_WRITES.contains(&permission))
    }
}

/// An app registered in a Firebase project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub app_id: String,
    pub project_number: String,
    pub project_id: String,
    pub platform: Platform,
    /// The package name, bundle ID or web ID.
    pub namespace: String,
    pub display_name: Option<String>,
    /// Removed from the project, and not yet gone for good.
    pub deleted: bool,
}

#[derive(Debug, Clone)]
struct Project {
    number: String,
    id: String,
    display_name: String,
    deleted: bool,
}

struct Inner {
    projects: Vec<Project>,
    apps: Vec<App>,
    grants: Vec<(String, String, Role)>,
    /// (Google Cloud project ID, service) pairs that are switched off.
    disabled: HashSet<(String, String)>,
    page_limit: usize,
}

/// The Firebase projects Google knows, their apps and who may read them.
#[derive(Clone)]
pub struct Firebase {
    accounts: Accounts,
    inner: Arc<Mutex<Inner>>,
}

/// An error in the shape every Google API answers with
/// (<https://google.aip.dev/193>).
pub(crate) fn status(code: u16, status: &str, message: &str, details: Vec<Value>) -> Response {
    let mut error = json!({ "code": code, "message": message, "status": status });
    if !details.is_empty() {
        error["details"] = Value::Array(details);
    }
    json(code, json!({ "error": error }))
}

pub(crate) fn invalid_argument(message: &str) -> Response {
    status(400, "INVALID_ARGUMENT", message, Vec::new())
}

pub(crate) fn permission_denied() -> Response {
    status(
        403,
        "PERMISSION_DENIED",
        "The caller does not have permission",
        Vec::new(),
    )
}

pub(crate) fn not_found() -> Response {
    status(
        404,
        "NOT_FOUND",
        "Requested entity was not found.",
        Vec::new(),
    )
}

/// What the stand-in answers for a documented feature it does not model, so
/// a test that needs it fails loudly instead of passing on a guess.
pub(crate) fn not_modelled(what: &str) -> Response {
    status(
        501,
        "UNIMPLEMENTED",
        &format!("The stand-in does not model {what}"),
        Vec::new(),
    )
}

/// The parts of a Firebase app ID, `1:<project number>:<platform>:<hash>`.
/// The documents call the ID an opaque token; this is the form Firebase
/// issues, and the one its own tools take the project number from.
pub(crate) fn app_id_parts(app_id: &str) -> Option<(&str, Platform)> {
    let mut parts = app_id.split(':');
    let (version, project, platform, hash) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let platform = match platform {
        "android" => Platform::Android,
        "ios" => Platform::Ios,
        "web" => Platform::Web,
        _ => return None,
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let known = digits(version)
        && digits(project)
        && !hash.is_empty()
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && parts.next().is_none();
    known.then_some((project, platform))
}

/// `page_size` -> `pageSize`: Google takes a query parameter under either
/// name, part by part.
pub(crate) fn camel(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut upper = false;
    for letter in name.chars() {
        match letter {
            '_' => upper = true,
            '.' => {
                upper = false;
                out.push('.');
            }
            letter if upper => {
                out.extend(letter.to_uppercase());
                upper = false;
            }
            letter => out.push(letter),
        }
    }
    out
}

/// The query with every name in camel case, or the refusal Google sends for
/// a parameter the method does not have.
pub(crate) fn known_query(
    query: Vec<(String, String)>,
    known: &[&str],
) -> Result<Vec<(String, String)>, Response> {
    query
        .into_iter()
        .filter(|(name, _)| !SYSTEM_PARAMETERS.contains(&name.as_str()))
        .map(|(name, value)| {
            let name = camel(&name);
            if known.contains(&name.as_str()) {
                Ok((name, value))
            } else {
                Err(invalid_argument(&format!(
                    "Invalid JSON payload received. Unknown name \"{name}\": Cannot bind query parameter. Field '{name}' could not be found in request message."
                )))
            }
        })
        .collect()
}

pub(crate) fn one<'a>(query: &'a [(String, String)], name: &str) -> Option<&'a str> {
    query
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

pub(crate) fn page_token(parts: &[String]) -> String {
    URL_SAFE_NO_PAD.encode(parts.join("|"))
}

pub(crate) fn read_page_token(token: &str) -> Option<Vec<String>> {
    let bytes = URL_SAFE_NO_PAD.decode(token).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    Some(text.split('|').map(str::to_string).collect())
}

/// `pageSize`, which "cannot be negative". Zero is "not specified".
fn page_size(query: &[(String, String)], limit: usize) -> Result<usize, Response> {
    let Some(raw) = one(query, "pageSize") else {
        return Ok(limit);
    };
    match raw.parse::<i32>() {
        Ok(size) if size < 0 => Err(invalid_argument("page_size cannot be negative")),
        Ok(0) => Ok(limit),
        Ok(size) => Ok((size as usize).min(limit)),
        Err(_) => Err(invalid_argument(&format!(
            "Invalid value at 'page_size' (TYPE_INT32), \"{raw}\""
        ))),
    }
}

/// One page of `all`, and the token of the next if there is one.
fn page<T>(
    all: Vec<T>,
    query: &[(String, String)],
    limit: usize,
) -> Result<(Vec<T>, Option<String>), Response> {
    let size = page_size(query, limit)?;
    let offset = match one(query, "pageToken").filter(|token| !token.is_empty()) {
        None => 0,
        Some(token) => read_page_token(token)
            .and_then(|parts| parts.first()?.parse::<usize>().ok())
            .filter(|offset| *offset <= all.len())
            .ok_or_else(|| invalid_argument("Invalid page token"))?,
    };
    let next = (offset + size < all.len()).then(|| page_token(&[(offset + size).to_string()]));
    Ok((all.into_iter().skip(offset).take(size).collect(), next))
}

fn shows_deleted(query: &[(String, String)]) -> bool {
    one(query, "showDeleted") == Some("true")
}

/// A checksum of the resource, as AIP-154 asks for. Its form is opaque.
fn etag(of: &str) -> String {
    format!("1_{}", URL_SAFE_NO_PAD.encode(of))
}

fn project_json(project: &Project) -> Value {
    json!({
        "name": format!("projects/{}", project.id),
        "projectId": project.id,
        "projectNumber": project.number,
        "displayName": project.display_name,
        "state": if project.deleted { "DELETED" } else { "ACTIVE" },
        "etag": etag(&project.id),
    })
}

fn state_of(app: &App) -> &'static str {
    if app.deleted { "DELETED" } else { "ACTIVE" }
}

/// An app's resource name. Whatever the caller named the project by, "the
/// value for PROJECT_IDENTIFIER in any response body will be the ProjectId".
fn app_name(app: &App) -> String {
    format!(
        "projects/{}/{}/{}",
        app.project_id,
        app.platform.collection(),
        app.app_id
    )
}

fn with_display_name(mut body: Value, app: &App) -> Value {
    if let Some(name) = &app.display_name {
        body["displayName"] = json!(name);
    }
    body
}

/// `FirebaseAppInfo`, the summary `searchApps` lists.
fn app_info(app: &App) -> Value {
    let body = json!({
        "name": app_name(app),
        "appId": app.app_id,
        "platform": app.platform.as_str(),
        "namespace": app.namespace,
        "apiKeyId": "stand-in-api-key-id",
        "state": state_of(app),
    });
    with_display_name(body, app)
}

/// `AndroidApp` or `IosApp`.
fn app_resource(app: &App) -> Value {
    let identifier = match app.platform {
        Platform::Android => "packageName",
        Platform::Ios => "bundleId",
        Platform::Web => "webId",
    };
    let mut body = json!({
        "name": app_name(app),
        "appId": app.app_id,
        "projectId": app.project_id,
        "apiKeyId": "stand-in-api-key-id",
        "state": state_of(app),
        "etag": etag(&app.app_id),
    });
    body[identifier] = json!(app.namespace);
    with_display_name(body, app)
}

impl Firebase {
    pub fn new(_shared: &Shared, accounts: &Accounts) -> Self {
        Self {
            accounts: accounts.clone(),
            inner: Arc::new(Mutex::new(Inner {
                projects: Vec::new(),
                apps: Vec::new(),
                grants: Vec::new(),
                disabled: HashSet::new(),
                page_limit: PAGE_LIMIT,
            })),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1beta1/projects", get(list_projects))
            .route("/v1beta1/projects/{*rest}", get(under_projects))
            .with_state(self.clone())
    }

    /// Adds a Firebase project. It is also a Google Cloud project, with the
    /// same number and ID.
    pub fn add_project(&self, number: &str, id: &str) {
        assert!(
            !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()),
            "a project number is digits, such as 1234567890: {number}"
        );
        let mut inner = self.inner.lock().unwrap();
        assert!(
            !inner
                .projects
                .iter()
                .any(|known| known.number == number || known.id == id),
            "project {id} ({number}) is already there"
        );
        inner.projects.push(Project {
            number: number.to_string(),
            id: id.to_string(),
            display_name: id.to_string(),
            deleted: false,
        });
    }

    /// Registers an app in a project (named by number or ID). `app_id` is
    /// `1:<project number>:<android|ios|web>:<hex>`, as Firebase issues them,
    /// and `namespace` the package name or bundle ID.
    pub fn add_app(&self, project: &str, app_id: &str, platform: Platform, namespace: &str) {
        let mut inner = self.inner.lock().unwrap();
        let project = inner
            .project(project)
            .unwrap_or_else(|| panic!("add_project comes before add_app: {project}"))
            .clone();
        assert_eq!(
            app_id_parts(app_id),
            Some((project.number.as_str(), platform)),
            "the app ID of a {platform:?} app in project {} is 1:{}:<platform>:<hex>",
            project.id,
            project.number
        );
        assert!(
            !inner.apps.iter().any(|app| app.app_id == app_id),
            "app {app_id} is already there"
        );
        inner.apps.push(App {
            app_id: app_id.to_string(),
            project_number: project.number,
            project_id: project.id,
            platform,
            namespace: namespace.to_string(),
            display_name: None,
            deleted: false,
        });
    }

    /// The name people gave the app. Without one, Google leaves the field out.
    pub fn name_app(&self, app_id: &str, display_name: &str) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(app) = inner.apps.iter_mut().find(|app| app.app_id == app_id) {
            app.display_name = Some(display_name.to_string());
        }
    }

    /// Removes an app from its project: it is `DELETED`, listed only on
    /// request, and Crashlytics no longer knows it.
    pub fn remove_app(&self, app_id: &str) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(app) = inner.apps.iter_mut().find(|app| app.app_id == app_id) {
            app.deleted = true;
        }
    }

    /// Soft-deletes a project: lists leave it out, and reads are refused.
    pub fn delete_project(&self, project: &str) {
        let mut inner = self.inner.lock().unwrap();
        let number = inner.project(project).map(|found| found.number.clone());
        for known in &mut inner.projects {
            if Some(&known.number) == number.as_ref() {
                known.deleted = true;
            }
        }
    }

    /// Gives a service account a role in a project, as in the Firebase
    /// console under Users and permissions.
    pub fn grant(&self, email: &str, project: &str, role: Role) {
        let mut inner = self.inner.lock().unwrap();
        let number = inner
            .project(project)
            .unwrap_or_else(|| panic!("add_project comes before grant: {project}"))
            .number
            .clone();
        inner.grants.push((email.to_string(), number, role));
    }

    /// Gives a service account the Firebase Crashlytics Viewer role.
    pub fn grant_viewer(&self, email: &str, project: &str) {
        self.grant(email, project, Role::CrashlyticsViewer);
    }

    /// Takes every role in a project from a service account.
    pub fn revoke(&self, email: &str, project: &str) {
        let mut inner = self.inner.lock().unwrap();
        let number = inner.project(project).map(|found| found.number.clone());
        inner
            .grants
            .retain(|(held, in_project, _)| held != email || Some(in_project) != number.as_ref());
    }

    /// Switches the Firebase Management API on or off in a Google Cloud
    /// project, by its ID. It counts for the service accounts of that
    /// project, whichever Firebase project they read. It starts switched on.
    pub fn enable_api(&self, cloud_project: &str, on: bool) {
        self.enable_service(cloud_project, SERVICE, on);
    }

    /// The most projects or apps a page holds, whatever the caller asks for.
    pub fn set_page_limit(&self, limit: usize) {
        self.inner.lock().unwrap().page_limit = limit.max(1);
    }

    /// The apps of a project, removed ones too.
    pub fn apps(&self, project: &str) -> Vec<App> {
        let inner = self.inner.lock().unwrap();
        let Some(number) = inner.project(project).map(|found| found.number.clone()) else {
            return Vec::new();
        };
        inner
            .apps
            .iter()
            .filter(|app| app.project_number == number)
            .cloned()
            .collect()
    }

    /// An app by its ID, removed or not.
    pub fn app(&self, app_id: &str) -> Option<App> {
        let inner = self.inner.lock().unwrap();
        inner.apps.iter().find(|app| app.app_id == app_id).cloned()
    }

    pub(crate) fn enable_service(&self, cloud_project: &str, service: &str, on: bool) {
        let mut inner = self.inner.lock().unwrap();
        let key = (cloud_project.to_string(), service.to_string());
        if on {
            inner.disabled.remove(&key);
        } else {
            inner.disabled.insert(key);
        }
    }

    /// The caller of a request with a live token of one of `scopes`, once
    /// `service` is switched on in the caller's own Google Cloud project.
    /// That is the project of the service account, not the one it reads:
    /// Google counts a service account's requests against its own project.
    pub(crate) fn caller(
        &self,
        headers: &HeaderMap,
        scopes: &[&str],
        service: &str,
        title: &str,
    ) -> Result<Caller, Response> {
        let caller = self.accounts.authorize(headers, scopes)?;
        let (id, number) = self.cloud_project_of(&caller.email);
        let off = self
            .inner
            .lock()
            .unwrap()
            .disabled
            .contains(&(id, service.to_string()));
        if off {
            return Err(service_disabled(&number, service, title));
        }
        Ok(caller)
    }

    /// The ID and number of the Google Cloud project a service account
    /// belongs to: `name@<project ID>.iam.gserviceaccount.com`.
    fn cloud_project_of(&self, email: &str) -> (String, String) {
        let id = email
            .split_once('@')
            .and_then(|(_, host)| host.split('.').next())
            .unwrap_or("stand-in")
            .to_string();
        let inner = self.inner.lock().unwrap();
        let number = match inner.projects.iter().find(|project| project.id == id) {
            Some(project) => project.number.clone(),
            // A Cloud project that is no Firebase project still has a number.
            None => {
                let sum = id.bytes().fold(7u64, |sum, byte| {
                    sum.wrapping_mul(131).wrapping_add(u64::from(byte))
                });
                format!("9{:011}", sum % 100_000_000_000)
            }
        };
        (id, number)
    }

    /// The number and ID of the project `named` by number or ID, where the
    /// caller holds `permission`. Google answers the same for a project that
    /// is not there and one the caller may not see.
    pub(crate) fn allowed(
        &self,
        caller: &Caller,
        named: &str,
        permission: &str,
    ) -> Result<(String, String), Response> {
        let inner = self.inner.lock().unwrap();
        let project = inner
            .project(named)
            .filter(|project| !project.deleted)
            .filter(|project| inner.holds(&caller.email, &project.number, permission))
            .ok_or_else(permission_denied)?;
        Ok((project.number.clone(), project.id.clone()))
    }
}

impl Inner {
    fn project(&self, named: &str) -> Option<&Project> {
        self.projects
            .iter()
            .find(|project| project.number == named || project.id == named)
    }

    fn holds(&self, email: &str, number: &str, permission: &str) -> bool {
        self.grants.iter().any(|(held, project, role)| {
            held == email && project == number && role.allows(permission)
        })
    }
}

/// The refusal for an API that is switched off in the caller's project. The
/// `ErrorInfo` is as in
/// <https://github.com/googleapis/googleapis/blob/master/google/api/error_reason.proto>
/// (`SERVICE_DISABLED`), in the whole shape of <https://google.aip.dev/193>.
/// Not documented: the wording of the message; it is the one Google sends
/// today.
fn service_disabled(number: &str, service: &str, title: &str) -> Response {
    let activation = format!(
        "https://console.developers.google.com/apis/api/{service}/overview?project={number}"
    );
    let message = format!(
        "{title} has not been used in project {number} before or it is disabled. Enable it by visiting {activation} then retry. If you enabled this API recently, wait a few minutes for the action to propagate to our systems and retry."
    );
    status(
        403,
        "PERMISSION_DENIED",
        &message,
        vec![
            json!({
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "SERVICE_DISABLED",
                "domain": "googleapis.com",
                "metadata": {
                    "consumer": format!("projects/{number}"),
                    "service": service,
                },
            }),
            json!({
                "@type": "type.googleapis.com/google.rpc.LocalizedMessage",
                "locale": "en-US",
                "message": message,
            }),
            json!({
                "@type": "type.googleapis.com/google.rpc.Help",
                "links": [{
                    "description": "Google developers console API activation",
                    "url": activation,
                }],
            }),
        ],
    )
}

/// `projects.list`: "each FirebaseProject accessible to the caller", active
/// ones unless `showDeleted`.
async fn list_projects(
    State(firebase): State<Firebase>,
    headers: HeaderMap,
    Query(query): Query<Vec<(String, String)>>,
) -> Response {
    let caller = match firebase.caller(&headers, &READ_SCOPES, SERVICE, TITLE) {
        Ok(caller) => caller,
        Err(refusal) => return refusal,
    };
    let answer = || {
        let query = known_query(query, &["pageSize", "pageToken", "showDeleted"])?;
        let inner = firebase.inner.lock().unwrap();
        let seen: Vec<Value> = inner
            .projects
            .iter()
            .filter(|project| !project.deleted || shows_deleted(&query))
            .filter(|project| inner.holds(&caller.email, &project.number, "firebase.projects.get"))
            .map(project_json)
            .collect();
        let (results, next) = page(seen, &query, inner.page_limit)?;
        let mut body = json!({ "results": results });
        if let Some(next) = next {
            body["nextPageToken"] = json!(next);
        }
        Ok(json(200, body))
    };
    answer().unwrap_or_else(|refusal: Response| refusal)
}

/// Everything under `projects/`: `projects.get`, `projects.searchApps`, and
/// the list and get of `androidApps` and `iosApps`.
async fn under_projects(
    State(firebase): State<Firebase>,
    headers: HeaderMap,
    Path(rest): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
) -> Response {
    let caller = match firebase.caller(&headers, &READ_SCOPES, SERVICE, TITLE) {
        Ok(caller) => caller,
        Err(refusal) => return refusal,
    };
    let parts: Vec<&str> = rest.split('/').collect();
    let answer = match parts.as_slice() {
        [project] => match project.split_once(':') {
            None => firebase.get_project(&caller, project, query),
            Some((project, "searchApps")) => firebase.search_apps(&caller, project, query),
            Some(_) => Err(not_found()),
        },
        [project, collection @ ("androidApps" | "iosApps")] => {
            firebase.list_apps(&caller, project, collection, query)
        }
        [project, collection @ ("androidApps" | "iosApps"), app_id] => {
            firebase.get_app(&caller, project, collection, app_id, query)
        }
        _ => Err(not_found()),
    };
    answer.unwrap_or_else(|refusal| refusal)
}

type Answer = Result<Response, Response>;

impl Firebase {
    fn get_project(&self, caller: &Caller, project: &str, query: Vec<(String, String)>) -> Answer {
        known_query(query, &[])?;
        let (number, _) = self.allowed(caller, project, "firebase.projects.get")?;
        let inner = self.inner.lock().unwrap();
        let project = inner.project(&number).ok_or_else(not_found)?;
        Ok(json(200, project_json(project)))
    }

    /// The active apps of a project the caller may list, the ones of
    /// `collection` only if one is given.
    fn listed(
        &self,
        caller: &Caller,
        project: &str,
        collection: Option<&str>,
        query: &[(String, String)],
    ) -> Result<Vec<App>, Response> {
        let (number, _) = self.allowed(caller, project, "firebase.clients.list")?;
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .apps
            .iter()
            .filter(|app| app.project_number == number)
            .filter(|app| !app.deleted || shows_deleted(query))
            .filter(|app| collection.is_none_or(|wanted| app.platform.collection() == wanted))
            .cloned()
            .collect())
    }

    fn page_limit(&self) -> usize {
        self.inner.lock().unwrap().page_limit
    }

    /// `projects.searchApps`: "all available Apps for the specified
    /// FirebaseProject", of every platform.
    fn search_apps(&self, caller: &Caller, project: &str, query: Vec<(String, String)>) -> Answer {
        let known = ["pageSize", "pageToken", "showDeleted", "filter"];
        let query = known_query(query, &known)?;
        if one(&query, "filter").is_some_and(|filter| !filter.is_empty()) {
            return Err(not_modelled("the filter of projects.searchApps"));
        }
        let apps = self.listed(caller, project, None, &query)?;
        let (apps, next) = page(apps, &query, self.page_limit())?;
        let mut body = json!({ "apps": apps.iter().map(app_info).collect::<Vec<_>>() });
        if let Some(next) = next {
            body["nextPageToken"] = json!(next);
        }
        Ok(json(200, body))
    }

    /// `projects.androidApps.list` and `projects.iosApps.list`.
    fn list_apps(
        &self,
        caller: &Caller,
        project: &str,
        collection: &str,
        query: Vec<(String, String)>,
    ) -> Answer {
        let query = known_query(query, &["pageSize", "pageToken", "showDeleted"])?;
        let apps = self.listed(caller, project, Some(collection), &query)?;
        let (apps, next) = page(apps, &query, self.page_limit())?;
        let mut body = json!({ "apps": apps.iter().map(app_resource).collect::<Vec<_>>() });
        if let Some(next) = next {
            body["nextPageToken"] = json!(next);
        }
        Ok(json(200, body))
    }

    /// `projects.androidApps.get` and `projects.iosApps.get`. An app ID is
    /// unique, so the project may be `-`.
    fn get_app(
        &self,
        caller: &Caller,
        project: &str,
        collection: &str,
        app_id: &str,
        query: Vec<(String, String)>,
    ) -> Answer {
        known_query(query, &[])?;
        let app = self
            .app(app_id)
            .filter(|app| app.platform.collection() == collection);
        let project = match (project, &app) {
            ("-", Some(app)) => app.project_number.clone(),
            // Not documented: what `-` answers for an app nobody has.
            ("-", None) => return Err(permission_denied()),
            (named, _) => named.to_string(),
        };
        let (number, _) = self.allowed(caller, &project, "firebase.clients.get")?;
        let app = app
            .filter(|app| app.project_number == number)
            .ok_or_else(not_found)?;
        Ok(json(200, app_resource(&app)))
    }
}
