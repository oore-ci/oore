//! The Firebase Crashlytics API, v1alpha, as in
//! <https://firebase.google.com/docs/reference/crashlytics/rest> and its
//! discovery document
//! <https://firebasecrashlytics.googleapis.com/$discovery/rest?version=v1alpha>:
//! the issues of an app, the events phones sent, and reports that count them.
//!
//! A test seeds issues, events and sessions. Every report counts the same
//! events and sessions, so their numbers agree with each other as they do
//! on the real service.
//!
//! Left out: web apps' own behaviour, `filterExpression`,
//! `users.deleteCrashReports`, `generateAlertPolicy` and
//! `profilingManagerConfig`.

mod reports;
mod schema;

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State as Held};
use axum::http::{HeaderMap, Method};
use axum::response::Response;
use axum::routing::any;
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};

use self::reports::{FILTER_PARAMETERS, Filters, time};
use super::firebase::{
    App, FIREBASE_SCOPE, Firebase, Platform, app_id_parts, invalid_argument, known_query,
    not_found, not_modelled, one,
};
use super::oauth::{Accounts, CLOUD_PLATFORM_SCOPE, Caller};
use crate::common::{Shared, json};

/// The name Google Cloud knows this API by.
pub const SERVICE: &str = "firebasecrashlytics.googleapis.com";
const TITLE: &str = "Firebase Crashlytics API";
/// The scopes the discovery document lists for every method. There is no
/// read-only one.
const SCOPES: [&str; 2] = [CLOUD_PLATFORM_SCOPE, FIREBASE_SCOPE];
/// Events are kept "within the 90-day retention window".
const RETENTION_DAYS: i64 = 90;
/// "A maximum of 100 events can be retrieved in a batch", and as many issues
/// changed.
const BATCH_MAX: usize = 100;
/// "The top 12 variants (subgroups) within the issue."
const VARIANTS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorType {
    /// A crash.
    Fatal,
    /// An error the app caught and reported.
    NonFatal,
    /// Application not responding, Android only.
    Anr,
}

impl ErrorType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Fatal => "FATAL",
            Self::NonFatal => "NON_FATAL",
            Self::Anr => "ANR",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Self::Fatal, Self::NonFatal, Self::Anr]
            .into_iter()
            .find(|known| known.as_str() == text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Open,
    Closed,
    Muted,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "OPEN",
            Self::Closed => "CLOSED",
            Self::Muted => "MUTED",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Self::Open, Self::Closed, Self::Muted]
            .into_iter()
            .find(|known| known.as_str() == text)
    }
}

/// What the Crashlytics analyzer says of an issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// It hits people early in a session.
    Early,
    /// Newly detected.
    Fresh,
    /// Closed before, and seen again.
    Regressed,
    /// It hits some people many times.
    Repetitive,
}

impl Signal {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Early => "SIGNAL_EARLY",
            Self::Fresh => "SIGNAL_FRESH",
            Self::Regressed => "SIGNAL_REGRESSED",
            Self::Repetitive => "SIGNAL_REPETITIVE",
        }
    }

    fn parse(text: &str) -> Option<Self> {
        [Self::Early, Self::Fresh, Self::Regressed, Self::Repetitive]
            .into_iter()
            .find(|known| known.as_str() == text)
    }
}

/// A version of the app: the version name and the version code or build
/// number. "One display_version can have many build_version."
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub display: String,
    pub build: String,
}

impl Version {
    pub fn new(display: &str, build: &str) -> Self {
        Self {
            display: display.to_string(),
            build: build.to_string(),
        }
    }

    /// `1.2.3 (456)`, what a version filter takes.
    pub fn display_name(&self) -> String {
        format!("{} ({})", self.display, self.build)
    }
}

/// A phone or tablet model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    /// `android.os.Build.BRAND`, such as `google`.
    pub manufacturer: String,
    /// `android.os.Build.MODEL`, such as `Pixel 8`.
    pub model: String,
    /// Such as `Pixel 8`. Google knows none for some models.
    pub marketing_name: String,
    /// Such as `Google`.
    pub company_name: String,
    pub architecture: String,
    /// `PHONE`, `TABLET`, `DESKTOP`, `TV` or `WATCH`.
    pub form_factor: String,
}

impl Device {
    pub fn new(manufacturer: &str, model: &str) -> Self {
        Self {
            manufacturer: manufacturer.to_string(),
            model: model.to_string(),
            marketing_name: String::new(),
            company_name: String::new(),
            architecture: String::new(),
            form_factor: "PHONE".to_string(),
        }
    }

    /// The names people know the device by, such as `Google` and `Pixel 8`.
    pub fn known_as(mut self, company_name: &str, marketing_name: &str) -> Self {
        self.company_name = company_name.to_string();
        self.marketing_name = marketing_name.to_string();
        self
    }

    /// `manufacturer (model)`, what a device filter takes.
    pub fn display_name(&self) -> String {
        format!("{} ({})", self.manufacturer, self.model)
    }

    fn json(&self) -> Value {
        json!({
            "displayName": self.display_name(),
            "manufacturer": self.manufacturer,
            "model": self.model,
            "marketingName": self.marketing_name,
            "companyName": self.company_name,
            "architecture": self.architecture,
            "formFactor": self.form_factor,
        })
    }
}

/// An operating system and its version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Os {
    /// `Android`, `iOS`, `iPadOS`. The real service says `Unknown` for the
    /// Android of some makers.
    pub os: String,
    /// Such as `15`.
    pub version: String,
    /// Whether the system was modified or jailbroken.
    pub modification_state: String,
}

impl Os {
    pub fn new(os: &str, version: &str) -> Self {
        Self {
            os: os.to_string(),
            version: version.to_string(),
            modification_state: String::new(),
        }
    }

    /// `Android (15)`, what an operating system filter takes.
    pub fn display_name(&self) -> String {
        format!("{} ({})", self.os, self.version)
    }

    fn json(&self) -> Value {
        json!({
            "displayName": self.display_name(),
            "os": self.os,
            "displayVersion": self.version,
            "modificationState": self.modification_state,
        })
    }
}

/// A set of similar events, as the Crashlytics analyzer groups them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub id: String,
    /// "Usually a source file or method name."
    pub title: String,
    /// "Usually a symbol or an exception message."
    pub subtitle: String,
    pub error_type: ErrorType,
    pub state: State,
    pub signals: Vec<Signal>,
    /// The version name it was first seen in, where that was longer ago
    /// than its events go back. Else its oldest event says.
    pub first_seen_version: Option<String>,
}

impl Issue {
    /// An open issue with no signals.
    pub fn new(id: &str, error_type: ErrorType, title: &str, subtitle: &str) -> Self {
        Self {
            id: id.to_string(),
            title: title.to_string(),
            subtitle: subtitle.to_string(),
            error_type,
            state: State::Open,
            signals: Vec::new(),
            first_seen_version: None,
        }
    }
}

/// One report from one phone.
#[derive(Debug, Clone)]
pub struct Event {
    /// The phone's clock when it happened.
    pub at: DateTime<Utc>,
    pub version: Version,
    pub device: Device,
    pub os: Os,
    /// The installation of the app, which is what Crashlytics counts as a
    /// user.
    pub installation: String,
    /// The Crashlytics session it happened in. The stand-in makes one up
    /// where a test gives none.
    pub session: Option<String>,
    /// The variant of the issue. Without one, the issue has a single
    /// variant.
    pub variant: Option<String>,
    /// The user ID the app set, if any.
    pub user: Option<String>,
    /// Whether Crashlytics kept the whole report. For a busy issue it keeps
    /// "a representative sample": the others are counted and cannot be read.
    pub details_kept: bool,
    /// The rest of the `Event`, in the field names of the documents: such as
    /// `exceptions`, `threads`, `logs`, `customKeys`, `memory`. A field the
    /// documents do not have is refused.
    pub detail: Value,
}

impl Event {
    /// A kept report from a Pixel 8 on Android 15, or an iPhone on iOS 18.
    pub fn new(at: DateTime<Utc>, version: &Version, installation: &str) -> Self {
        Self {
            at,
            version: version.clone(),
            device: Device::new("google", "Pixel 8").known_as("Google", "Pixel 8"),
            os: Os::new("Android", "15"),
            installation: installation.to_string(),
            session: None,
            variant: None,
            user: None,
            details_kept: true,
            detail: json!({}),
        }
    }
}

/// The names Google knows a seeded event by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    /// `projects/{number}/apps/{app}/events/{id}`: what `events:batchGet`
    /// takes.
    pub name: String,
    /// The end of `name`: the session and the event, such as `6A32_1954`.
    pub id: String,
    /// The event's `eventId` field: the second half of `id` only.
    pub event_id: String,
}

/// A note someone left on an issue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Note {
    pub id: String,
    pub author: String,
    pub body: String,
    pub created: DateTime<Utc>,
}

struct StoredIssue {
    app: String,
    seed: Issue,
    state: State,
    state_updated: Option<DateTime<Utc>>,
    signals: Vec<Signal>,
    notes: Vec<Note>,
    notes_made: u64,
}

struct StoredEvent {
    app: String,
    issue: String,
    variant: String,
    session: String,
    event_id: String,
    at: DateTime<Utc>,
    version: Version,
    device: Device,
    os: Os,
    installation: String,
    user: Option<String>,
    details_kept: bool,
    detail: Value,
}

impl StoredEvent {
    /// The end of the event's resource name.
    fn id(&self) -> String {
        format!("{}_{}", self.session, self.event_id)
    }
}

struct StoredSession {
    app: String,
    id: String,
    at: DateTime<Utc>,
    version: Version,
    device: Device,
    os: Os,
    installation: String,
}

#[derive(Default)]
struct Inner {
    issues: Vec<StoredIssue>,
    events: Vec<StoredEvent>,
    sessions: Vec<StoredSession>,
    /// Versions on the production track.
    released: Vec<(String, Version)>,
    made: u64,
}

impl Inner {
    fn issue(&self, app: &str, id: &str) -> Option<&StoredIssue> {
        self.issues
            .iter()
            .find(|issue| issue.app == app && issue.seed.id == id)
    }

    fn issue_mut(&mut self, app: &str, id: &str) -> Option<&mut StoredIssue> {
        self.issues
            .iter_mut()
            .find(|issue| issue.app == app && issue.seed.id == id)
    }

    fn is_released(&self, app: &str, version: &Version) -> bool {
        self.released
            .iter()
            .any(|(of, released)| of == app && released == version)
    }

    /// `Version`. `tracks` are the Play tracks the version is available in.
    fn version_json(&self, app: &str, version: &Version) -> Value {
        let mut body = json!({
            "displayName": version.display_name(),
            "displayVersion": version.display,
            "buildVersion": version.build,
        });
        if self.is_released(app, version)
            && app_id_parts(app).is_some_and(|(_, on)| on == Platform::Android)
        {
            body["tracks"] = json!([{ "type": "TRACK_TYPE_PROD", "title": "prod" }]);
        }
        body
    }

    fn events_of<'a>(&'a self, issue: &'a StoredIssue) -> impl Iterator<Item = &'a StoredEvent> {
        self.events
            .iter()
            .filter(|event| event.app == issue.app && event.issue == issue.seed.id)
    }
}

/// `projects/{number}/apps/{app}`. Not documented: whether names in answers
/// carry the project's number or its ID. The stand-in writes the number,
/// which is also what an app ID carries.
fn app_name(app: &App) -> String {
    format!("projects/{}/apps/{}", app.project_number, app.app_id)
}

fn event_name(app: &App, event: &StoredEvent) -> String {
    format!("{}/events/{}", app_name(app), event.id())
}

/// A link to the Firebase console. Not documented: its form.
fn console_link(app: &App, path: &str, filters: Option<&Filters>) -> String {
    let platform = match app.platform {
        Platform::Android => "android",
        Platform::Ios => "ios",
        Platform::Web => "web",
    };
    let mut link = format!(
        "https://console.firebase.google.com/project/{}/crashlytics/app/{platform}:{}/issues/{path}",
        app.project_id, app.namespace
    );
    // "The link will be configured with the same time interval and filters
    // as the request."
    if let Some(filters) = filters {
        link.push_str(&format!(
            "?time={}:{}",
            filters.start.timestamp_millis(),
            filters.end.timestamp_millis()
        ));
    }
    link
}

fn variant_json(inner: &Inner, app: &App, issue: &StoredIssue, variant: &str) -> Value {
    let sample = inner
        .events_of(issue)
        .filter(|event| event.variant == variant && event.details_kept)
        .max_by_key(|event| event.at)
        .map(|event| event_name(app, event));
    json!({
        "id": variant,
        "sampleEvent": sample,
        "uri": console_link(app, &format!("{}?variant={variant}", issue.seed.id), None),
    })
}

/// `Issue`. In a report its sample event and its link follow the report's
/// filters. Its variants are there only when it is asked for alone: "This
/// field will be empty when multiple issues are requested."
fn issue_json(
    inner: &Inner,
    app: &App,
    issue: &StoredIssue,
    filters: Option<&Filters>,
    with_variants: bool,
) -> Value {
    let all: Vec<&StoredEvent> = inner.events_of(issue).collect();
    let first = all.iter().min_by_key(|event| event.at);
    let last = all.iter().max_by_key(|event| event.at);
    let sample = all
        .iter()
        .filter(|event| event.details_kept)
        .filter(|event| filters.is_none_or(|filters| filters.takes(event, issue)))
        .max_by_key(|event| event.at)
        .map(|event| event_name(app, event));
    let signals: Vec<Value> = issue
        .signals
        .iter()
        .map(|signal| json!({ "signal": signal.as_str() }))
        .collect();
    let mut body = json!({
        "name": format!("{}/issues/{}", app_name(app), issue.seed.id),
        "id": issue.seed.id,
        "title": issue.seed.title,
        "subtitle": issue.seed.subtitle,
        "errorType": issue.seed.error_type.as_str(),
        "state": issue.state.as_str(),
        "stateUpdateTime": issue.state_updated.map(time),
        "signals": signals,
        "firstSeenVersion": issue
            .seed
            .first_seen_version
            .clone()
            .or_else(|| first.map(|event| event.version.display.clone())),
        "lastSeenVersion": last.map(|event| event.version.display.clone()),
        "firstSeenTime": first.map(|event| time(event.at)),
        "lastSeenTime": last.map(|event| time(event.at)),
        "sampleEvent": sample,
        "notesCount": issue.notes.len().to_string(),
        "uri": console_link(app, &issue.seed.id, filters),
    });
    if with_variants {
        let mut counts: Vec<(String, usize)> = Vec::new();
        for event in &all {
            match counts.iter_mut().find(|(id, _)| *id == event.variant) {
                Some((_, count)) => *count += 1,
                None => counts.push((event.variant.clone(), 1)),
            }
        }
        counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let variants: Vec<Value> = counts
            .iter()
            .take(VARIANTS)
            .map(|(id, _)| variant_json(inner, app, issue, id))
            .collect();
        body["variants"] = json!(variants);
    }
    body
}

fn event_json(inner: &Inner, app: &App, event: &StoredEvent) -> Value {
    let mut body = event.detail.clone();
    let Some(issue) = inner.issue(&event.app, &event.issue) else {
        return body;
    };
    let computed = json!({
        "name": event_name(app, event),
        "eventId": event.event_id,
        "platform": app.platform.as_str(),
        "bundleOrPackage": app.namespace,
        "eventTime": time(event.at),
        // Not documented: how long after the phone's clock Google has it.
        "receivedTime": time(event.at + Duration::seconds(2)),
        "issue": issue_json(inner, app, issue, None, false),
        "issueVariant": variant_json(inner, app, issue, &event.variant),
        "issueTitle": issue.seed.title,
        "issueSubtitle": issue.seed.subtitle,
        "installationUuid": event.installation,
        "crashlyticsSessionId": event.session,
        "version": inner.version_json(&event.app, &event.version),
        "device": event.device.json(),
        "operatingSystem": event.os.json(),
        "user": { "id": event.user },
    });
    if let (Value::Object(body), Value::Object(computed)) = (&mut body, computed) {
        body.extend(computed);
    }
    body
}

/// The Crashlytics data Google holds.
#[derive(Clone)]
pub struct Crashlytics {
    shared: Shared,
    firebase: Firebase,
    inner: Arc<Mutex<Inner>>,
}

impl Crashlytics {
    pub fn new(shared: &Shared, _accounts: &Accounts, firebase: &Firebase) -> Self {
        Self {
            shared: shared.clone(),
            firebase: firebase.clone(),
            inner: Arc::default(),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1alpha/projects/{*rest}", any(under_projects))
            .with_state(self.clone())
    }

    fn now(&self) -> DateTime<Utc> {
        self.shared.clock.now_utc()
    }

    /// Switches the Crashlytics API on or off in a Google Cloud project, by
    /// its ID. It counts for the service accounts of that project, whichever
    /// Firebase project they read. It starts switched on: on the real
    /// service someone has to switch it on first.
    pub fn enable_api(&self, cloud_project: &str, on: bool) {
        self.firebase.enable_service(cloud_project, SERVICE, on);
    }

    fn known_app(&self, app_id: &str) -> App {
        self.firebase
            .app(app_id)
            .unwrap_or_else(|| panic!("firebase.add_app comes first: {app_id}"))
    }

    /// Adds an issue to an app.
    pub fn add_issue(&self, app_id: &str, issue: Issue) {
        self.known_app(app_id);
        let mut inner = self.inner.lock().unwrap();
        assert!(
            inner.issue(app_id, &issue.id).is_none(),
            "issue {} is already there",
            issue.id
        );
        inner.issues.push(StoredIssue {
            app: app_id.to_string(),
            state: issue.state,
            state_updated: None,
            signals: issue.signals.clone(),
            seed: issue,
            notes: Vec::new(),
            notes_made: 0,
        });
    }

    /// Adds an event to an issue. Every report counts it from now on, and
    /// the session it happened in counts as use of the app. An event of a
    /// closed issue opens it again and marks it as regressed
    /// (<https://firebase.google.com/docs/crashlytics/troubleshooting#regressed-issues>;
    /// the real rule also looks at how long the issue was closed).
    pub fn add_event(&self, app_id: &str, issue_id: &str, event: Event) -> Added {
        let app = self.known_app(app_id);
        let mut detail = event.detail;
        if let Err(wrong) = schema::check_seed(&mut detail) {
            panic!("an event's detail follows Google's documents: {wrong}");
        }
        let mut inner = self.inner.lock().unwrap();
        inner.made += 1;
        let made = inner.made;
        let issue = inner
            .issue_mut(app_id, issue_id)
            .unwrap_or_else(|| panic!("add_issue comes before add_event: {issue_id}"));
        if issue.state == State::Closed {
            issue.state = State::Open;
            issue.state_updated = Some(event.at);
            if !issue.signals.contains(&Signal::Regressed) {
                issue.signals.push(Signal::Regressed);
            }
        }
        // Not documented: the form of these IDs. The real ones look alike.
        let session = event
            .session
            .unwrap_or_else(|| format!("6A32F0{made:010X}"));
        let stored = StoredEvent {
            app: app_id.to_string(),
            issue: issue_id.to_string(),
            variant: event.variant.unwrap_or_else(|| issue_id.to_string()),
            session: session.clone(),
            event_id: (1953 + made).to_string(),
            at: event.at,
            version: event.version.clone(),
            device: event.device.clone(),
            os: event.os.clone(),
            installation: event.installation.clone(),
            user: event.user,
            details_kept: event.details_kept,
            detail,
        };
        let added = Added {
            name: event_name(&app, &stored),
            id: stored.id(),
            event_id: stored.event_id.clone(),
        };
        inner.events.push(stored);
        inner.sessions.push(StoredSession {
            app: app_id.to_string(),
            id: session,
            at: event.at,
            version: event.version,
            device: event.device,
            os: event.os,
            installation: event.installation,
        });
        added
    }

    /// Adds a session without a crash for each of `installations`: use of
    /// the app that the reports count as users and sessions.
    pub fn add_sessions(
        &self,
        app_id: &str,
        at: DateTime<Utc>,
        version: &Version,
        device: &Device,
        os: &Os,
        installations: &[&str],
    ) {
        self.known_app(app_id);
        let mut inner = self.inner.lock().unwrap();
        for installation in installations {
            inner.made += 1;
            let id = format!("5E5510{:010X}", inner.made);
            inner.sessions.push(StoredSession {
                app: app_id.to_string(),
                id,
                at,
                version: version.clone(),
                device: device.clone(),
                os: os.clone(),
                installation: installation.to_string(),
            });
        }
    }

    /// [`Crashlytics::add_sessions`] for `count` installations named
    /// `user-0`, `user-1` and so on, on the device of [`Event::new`]. The
    /// same names on another day are the same people.
    pub fn add_users(&self, app_id: &str, at: DateTime<Utc>, version: &Version, count: usize) {
        let names: Vec<String> = (0..count).map(|index| format!("user-{index}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let like = Event::new(at, version, "");
        self.add_sessions(app_id, at, version, &like.device, &like.os, &names);
    }

    /// Puts a version on the production track, so `releaseVersions` lists
    /// it once it has events or sessions.
    pub fn release(&self, app_id: &str, version: &Version) {
        let mut inner = self.inner.lock().unwrap();
        if !inner.is_released(app_id, version) {
            inner.released.push((app_id.to_string(), version.clone()));
        }
    }

    /// Closes, mutes or opens an issue, as someone does in the console.
    pub fn set_issue_state(&self, app_id: &str, issue_id: &str, state: State) {
        let now = self.now();
        let mut inner = self.inner.lock().unwrap();
        if let Some(issue) = inner.issue_mut(app_id, issue_id) {
            issue.state = state;
            issue.state_updated = Some(now);
        }
    }

    pub fn issue_state(&self, app_id: &str, issue_id: &str) -> Option<State> {
        let inner = self.inner.lock().unwrap();
        inner.issue(app_id, issue_id).map(|issue| issue.state)
    }

    pub fn issue_signals(&self, app_id: &str, issue_id: &str) -> Vec<Signal> {
        let inner = self.inner.lock().unwrap();
        inner
            .issue(app_id, issue_id)
            .map(|issue| issue.signals.clone())
            .unwrap_or_default()
    }

    /// The notes of an issue, oldest first.
    pub fn notes(&self, app_id: &str, issue_id: &str) -> Vec<Note> {
        let inner = self.inner.lock().unwrap();
        inner
            .issue(app_id, issue_id)
            .map(|issue| issue.notes.clone())
            .unwrap_or_default()
    }

    /// How many events an issue has, kept in whole or not.
    pub fn event_count(&self, app_id: &str, issue_id: &str) -> usize {
        let inner = self.inner.lock().unwrap();
        inner
            .events
            .iter()
            .filter(|event| event.app == app_id && event.issue == issue_id)
            .count()
    }

    /// Whether an event is still inside the retention window.
    fn retained(&self, event: &StoredEvent) -> bool {
        event.at >= self.now() - Duration::days(RETENTION_DAYS)
    }
}

/// What a request is about, once it may be answered.
struct Asked<'a> {
    caller: &'a Caller,
    app: App,
    query: Vec<(String, String)>,
    body: &'a [u8],
}

type Answer = Result<Response, Response>;

/// Every method: all of them are under `projects/{project}/apps/{app}`.
async fn under_projects(
    Held(crashlytics): Held<Crashlytics>,
    method: Method,
    headers: HeaderMap,
    Path(rest): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
    body: Bytes,
) -> Response {
    let caller = match crashlytics
        .firebase
        .caller(&headers, &SCOPES, SERVICE, TITLE)
    {
        Ok(caller) => caller,
        Err(refusal) => return refusal,
    };
    crashlytics
        .route(&caller, &method, &rest, query, &body)
        .unwrap_or_else(|refusal| refusal)
}

impl Crashlytics {
    fn route(
        &self,
        caller: &Caller,
        method: &Method,
        rest: &str,
        query: Vec<(String, String)>,
        body: &[u8],
    ) -> Answer {
        let parts: Vec<&str> = rest.split('/').collect();
        let [project, "apps", app_id, under @ ..] = parts.as_slice() else {
            return Err(not_found());
        };
        // A custom method on the app itself, such as `:generateAlertPolicy`.
        if app_id.ends_with(":generateAlertPolicy") {
            return Err(not_modelled("generateAlertPolicy"));
        }
        // Not documented: which permission each method asks for. These
        // follow what each permission is said to allow in
        // <https://firebase.google.com/docs/projects/iam/permissions>.
        let get = *method == Method::GET;
        let (permission, known): (&str, Vec<&str>) = match (method.as_str(), under) {
            ("GET", ["reports"]) => ("firebasecrashlytics.data.get", vec!["view"]),
            ("GET", ["reports", _]) => {
                let mut known = FILTER_PARAMETERS.to_vec();
                known.extend([
                    "pageSize",
                    "pageToken",
                    "granularity",
                    "metricsMode",
                    "view",
                    "filterExpression",
                    "filter.browser.displayNames",
                ]);
                ("firebasecrashlytics.data.get", known)
            }
            ("GET", ["events"]) => {
                let mut known = FILTER_PARAMETERS.to_vec();
                known.extend([
                    "pageSize",
                    "pageToken",
                    "readMask",
                    "filterExpression",
                    "filter.browser.displayNames",
                ]);
                ("firebasecrashlytics.sessions.get", known)
            }
            ("GET", ["events:batchGet"]) => (
                "firebasecrashlytics.sessions.get",
                vec!["names", "readMask"],
            ),
            ("GET", ["issues", _]) => ("firebasecrashlytics.issues.get", vec![]),
            ("PATCH", ["issues", _]) => ("firebasecrashlytics.issues.update", vec!["updateMask"]),
            ("POST", ["issues:batchUpdate"]) => ("firebasecrashlytics.issues.update", vec![]),
            ("GET", ["issues", _, "notes"]) => (
                "firebasecrashlytics.issues.get",
                vec!["pageSize", "pageToken"],
            ),
            ("POST", ["issues", _, "notes"]) => ("firebasecrashlytics.issues.update", vec![]),
            ("DELETE", ["issues", _, "notes", _]) => ("firebasecrashlytics.issues.update", vec![]),
            (_, ["profilingManagerConfig"]) => return Err(not_modelled("profilingManagerConfig")),
            (_, ["users", _, "crashReports"]) => {
                return Err(not_modelled("users.deleteCrashReports"));
            }
            _ => return Err(not_found()),
        };
        let query = known_query(query, &known)?;
        // Not documented: what a text that is no app ID answers. The real
        // service refuses it as an invalid argument, as this project saw.
        if app_id_parts(app_id).is_none() {
            return Err(invalid_argument(&format!(
                "Invalid app ID: \"{app_id}\". Expected format: 1:<project number>:<platform>:<hash>"
            )));
        }
        let (number, _) = self.firebase.allowed(caller, project, permission)?;
        let app = self
            .firebase
            .app(app_id)
            .filter(|app| app.project_number == number && !app.deleted)
            .ok_or_else(not_found)?;
        let asked = Asked {
            caller,
            app,
            query,
            body,
        };
        match under {
            ["reports"] => self.list_reports(&asked),
            ["reports", id] => self.get_report(&asked, id),
            ["events"] => self.list_events(&asked),
            ["events:batchGet"] => self.batch_get_events(&asked),
            ["issues", id] if get => self.get_issue(&asked, id),
            ["issues", id] => self.patch_issue(&asked, id),
            ["issues:batchUpdate"] => self.batch_update_issues(&asked),
            ["issues", id, "notes"] if get => self.list_notes(&asked, id),
            ["issues", id, "notes"] => self.create_note(&asked, id),
            ["issues", id, "notes", note] => self.delete_note(&asked, id, note),
            _ => Err(not_found()),
        }
    }

    /// `reports.list`. "`REPORT_VIEW_FULL` is not supported for list
    /// operations."
    fn list_reports(&self, asked: &Asked<'_>) -> Answer {
        match one(&asked.query, "view") {
            None | Some("REPORT_VIEW_UNSPECIFIED" | "REPORT_VIEW_BASIC") => {
                Ok(json(200, reports::list(&asked.app)))
            }
            Some(_) => Err(invalid_argument(
                "REPORT_VIEW_FULL is not supported for list operations",
            )),
        }
    }

    fn get_report(&self, asked: &Asked<'_>, id: &str) -> Answer {
        let inner = self.inner.lock().unwrap();
        let report = reports::get(&inner, &asked.app, id, &asked.query, self.now())?;
        Ok(json(200, report))
    }

    fn read_mask(asked: &Asked<'_>) -> Result<Option<Vec<Vec<String>>>, Response> {
        schema::read_mask(one(&asked.query, "readMask")).map_err(|wrong| invalid_argument(&wrong))
    }

    fn written(
        inner: &Inner,
        app: &App,
        event: &StoredEvent,
        mask: Option<&[Vec<String>]>,
    ) -> Value {
        let whole = schema::written(event_json(inner, app, event));
        match mask {
            Some(paths) => schema::masked(&whole, paths),
            None => whole,
        }
    }

    /// `events.list`: the events "for which full event details were
    /// retained", newest first.
    fn list_events(&self, asked: &Asked<'_>) -> Answer {
        if one(&asked.query, "filterExpression").is_some_and(|expression| !expression.is_empty()) {
            return Err(not_modelled("filterExpression"));
        }
        let filters = Filters::read(&asked.query, self.now())?;
        // "filter.issue.id is required."
        if filters.issue_id.is_none() {
            return Err(invalid_argument("filter.issue.id is required"));
        }
        let mask = Self::read_mask(asked)?;
        let inner = self.inner.lock().unwrap();
        let mut events: Vec<&StoredEvent> = inner
            .events
            .iter()
            .filter(|event| event.app == asked.app.app_id && event.details_kept)
            .filter(|event| self.retained(event))
            .filter(|event| {
                inner
                    .issue(&event.app, &event.issue)
                    .is_some_and(|issue| filters.takes(event, issue))
            })
            .collect();
        events.sort_by_key(|event| std::cmp::Reverse(event.at));
        // Not documented: the most events of a page. The stand-in has the
        // limits of a report: 25 without a size, 100 at most.
        let (events, next) = reports::paged(events, &asked.query, self.now())?;
        let events: Vec<Value> = events
            .into_iter()
            .map(|event| Self::written(&inner, &asked.app, event, mask.as_deref()))
            .collect();
        let mut body = json!({});
        if !events.is_empty() {
            body["events"] = Value::Array(events);
        }
        if let Some(next) = next {
            body["nextPageToken"] = json!(next);
        }
        Ok(json(200, body))
    }

    /// `events.batchGet`: events by their whole resource names. "Every
    /// entry in `names` must match the `parent` app and project (`project`
    /// may be `-`), or the entire request fails with `INVALID_ARGUMENT`."
    /// One that is not there, was not kept or is too old is left out.
    fn batch_get_events(&self, asked: &Asked<'_>) -> Answer {
        let names: Vec<&str> = asked
            .query
            .iter()
            .filter(|(name, _)| name == "names")
            .map(|(_, value)| value.as_str())
            .collect();
        if names.is_empty() {
            return Err(invalid_argument("names is required"));
        }
        if names.len() > BATCH_MAX {
            return Err(invalid_argument(
                "A maximum of 100 events can be retrieved in a batch",
            ));
        }
        let mask = Self::read_mask(asked)?;
        let app = &asked.app;
        let mut ids = Vec::new();
        for name in &names {
            let parts: Vec<&str> = name.split('/').collect();
            let id = match parts.as_slice() {
                ["projects", project, "apps", of, "events", id]
                    if *of == app.app_id
                        && !id.is_empty()
                        && [app.project_number.as_str(), app.project_id.as_str(), "-"]
                            .contains(project) =>
                {
                    *id
                }
                _ => {
                    return Err(invalid_argument(&format!(
                        "Invalid event name \"{name}\". Expected format: \"{}/events/{{event_id}}\"",
                        app_name(app)
                    )));
                }
            };
            ids.push(id);
        }
        let inner = self.inner.lock().unwrap();
        // Not documented: the order of the events. The stand-in keeps the
        // order they were asked for in.
        let events: Vec<Value> = ids
            .iter()
            .filter_map(|id| {
                inner.events.iter().find(|event| {
                    event.app == app.app_id
                        && event.id() == *id
                        && event.details_kept
                        && self.retained(event)
                })
            })
            .map(|event| Self::written(&inner, app, event, mask.as_deref()))
            .collect();
        let mut body = json!({});
        if !events.is_empty() {
            body["events"] = Value::Array(events);
        }
        Ok(json(200, body))
    }

    fn written_issue(inner: &Inner, app: &App, issue: &StoredIssue, alone: bool) -> Value {
        without_defaults(issue_json(inner, app, issue, None, alone))
    }

    fn get_issue(&self, asked: &Asked<'_>, id: &str) -> Answer {
        let inner = self.inner.lock().unwrap();
        let issue = inner.issue(&asked.app.app_id, id).ok_or_else(not_found)?;
        Ok(json(
            200,
            Self::written_issue(&inner, &asked.app, issue, true),
        ))
    }

    /// The state an update asks for. "Currently only "state" is mutable."
    fn new_state(issue: &Value, mask: Option<&str>) -> Result<State, Response> {
        let mask = mask.map(str::trim).filter(|mask| !mask.is_empty());
        if mask.is_some_and(|mask| mask != "state" && mask != "*") {
            return Err(invalid_argument(
                "Invalid update_mask: only \"state\" is mutable",
            ));
        }
        issue["state"]
            .as_str()
            .and_then(State::parse)
            .ok_or_else(|| invalid_argument("Invalid value at 'issue.state'"))
    }

    fn body_json(asked: &Asked<'_>) -> Result<Value, Response> {
        serde_json::from_slice(asked.body)
            .ok()
            .filter(Value::is_object)
            .ok_or_else(|| invalid_argument("Invalid JSON payload received."))
    }

    /// `issues.patch`: "Change the state of an issue."
    fn patch_issue(&self, asked: &Asked<'_>, id: &str) -> Answer {
        let state = Self::new_state(&Self::body_json(asked)?, one(&asked.query, "updateMask"))?;
        let now = self.now();
        let mut inner = self.inner.lock().unwrap();
        let issue = inner
            .issue_mut(&asked.app.app_id, id)
            .ok_or_else(not_found)?;
        issue.state = state;
        issue.state_updated = Some(now);
        let issue = inner.issue(&asked.app.app_id, id).ok_or_else(not_found)?;
        Ok(json(
            200,
            Self::written_issue(&inner, &asked.app, issue, true),
        ))
    }

    /// `issues.batchUpdate`. "This method is not atomic": the issues before
    /// a wrong one stay changed.
    fn batch_update_issues(&self, asked: &Asked<'_>) -> Answer {
        let body = Self::body_json(asked)?;
        let requests = body["requests"].as_array().cloned().unwrap_or_default();
        if requests.is_empty() || requests.len() > BATCH_MAX {
            return Err(invalid_argument(
                "requests must hold between 1 and 100 issues",
            ));
        }
        let shared_mask = body["updateMask"].as_str();
        let prefix = format!("{}/issues/", app_name(&asked.app));
        let now = self.now();
        let mut inner = self.inner.lock().unwrap();
        let mut changed = Vec::new();
        for request in &requests {
            let own_mask = request["updateMask"].as_str();
            // "The update_mask field in the UpdateIssueRequest messages must
            // either be empty or match this field."
            if let (Some(shared), Some(own)) = (shared_mask, own_mask)
                && shared != own
            {
                return Err(invalid_argument("update_mask does not match the batch's"));
            }
            let state = Self::new_state(&request["issue"], own_mask.or(shared_mask))?;
            let name = request["issue"]["name"].as_str().unwrap_or_default();
            // The project of a name may be its ID as well as its number.
            let id = name
                .strip_prefix(&prefix)
                .or_else(|| {
                    let by_id = format!(
                        "projects/{}/apps/{}/issues/",
                        asked.app.project_id, asked.app.app_id
                    );
                    name.strip_prefix(&by_id)
                })
                .ok_or_else(|| invalid_argument("An issue's name must match the parent"))?
                .to_string();
            let issue = inner
                .issue_mut(&asked.app.app_id, &id)
                .ok_or_else(not_found)?;
            issue.state = state;
            issue.state_updated = Some(now);
            changed.push(id);
        }
        let issues: Vec<Value> = changed
            .iter()
            .filter_map(|id| inner.issue(&asked.app.app_id, id))
            .map(|issue| Self::written_issue(&inner, &asked.app, issue, false))
            .collect();
        Ok(json(200, json!({ "issues": issues })))
    }

    fn note_json(app: &App, issue: &str, note: &Note) -> Value {
        json!({
            "name": format!("{}/issues/{issue}/notes/{}", app_name(app), note.id),
            "author": note.author,
            "body": note.body,
            "createTime": time(note.created),
        })
    }

    /// `issues.notes.list`: "sorted in descending order by timestamp", 10 to
    /// a page unless asked otherwise.
    fn list_notes(&self, asked: &Asked<'_>, id: &str) -> Answer {
        let inner = self.inner.lock().unwrap();
        let issue = inner.issue(&asked.app.app_id, id).ok_or_else(not_found)?;
        let mut query = asked.query.clone();
        if one(&query, "pageSize").is_none() {
            query.push(("pageSize".to_string(), "10".to_string()));
        }
        let notes: Vec<&Note> = issue.notes.iter().rev().collect();
        let (notes, next) = reports::paged(notes, &query, self.now())?;
        let notes: Vec<Value> = notes
            .into_iter()
            .map(|note| Self::note_json(&asked.app, id, note))
            .collect();
        let mut body = json!({});
        if !notes.is_empty() {
            body["notes"] = Value::Array(notes);
        }
        if let Some(next) = next {
            body["nextPageToken"] = json!(next);
        }
        Ok(json(200, body))
    }

    /// `issues.notes.create`. The author is whoever asks.
    fn create_note(&self, asked: &Asked<'_>, id: &str) -> Answer {
        let body = Self::body_json(asked)?;
        let text = body["body"]
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| invalid_argument("A note needs a body"))?;
        let now = self.now();
        let mut inner = self.inner.lock().unwrap();
        let issue = inner
            .issue_mut(&asked.app.app_id, id)
            .ok_or_else(not_found)?;
        issue.notes_made += 1;
        let note = Note {
            id: format!("note-{}", issue.notes_made),
            author: asked.caller.email.clone(),
            body: text.to_string(),
            created: now,
        };
        issue.notes.push(note.clone());
        Ok(json(200, Self::note_json(&asked.app, id, &note)))
    }

    fn delete_note(&self, asked: &Asked<'_>, id: &str, note: &str) -> Answer {
        let mut inner = self.inner.lock().unwrap();
        let issue = inner
            .issue_mut(&asked.app.app_id, id)
            .ok_or_else(not_found)?;
        let before = issue.notes.len();
        issue.notes.retain(|known| known.id != note);
        if issue.notes.len() == before {
            return Err(not_found());
        }
        Ok(json(200, json!({})))
    }
}

/// An answer as Google's JSON writes it: without the fields that have their
/// default value (<https://protobuf.dev/programming-guides/json/>).
fn without_defaults(value: Value) -> Value {
    match value {
        Value::Object(entries) => Value::Object(
            entries
                .into_iter()
                .filter(|(name, value)| match value {
                    Value::Null => false,
                    Value::String(text) => {
                        !(text.is_empty() || (name == "notesCount" && text == "0"))
                    }
                    Value::Array(items) => !items.is_empty(),
                    _ => true,
                })
                .map(|(name, value)| (name, without_defaults(value)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(without_defaults).collect()),
        other => other,
    }
}
