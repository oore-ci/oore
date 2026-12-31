//! Reads what Crashlytics counts for each version of an app.
//!
//! Google marks this API as alpha: every number is optional here, and counts
//! of users and sessions are approximate. A user is one installation of the
//! app, so an app reinstalled on a device counts again.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::{google_error_message, int64};

pub mod crash;

/// Where the Crashlytics API answers.
fn base() -> &'static str {
    static BASE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        let origin = crate::google_origin("https://firebasecrashlytics.googleapis.com");
        format!("{origin}/v1alpha")
    })
}
pub const CRASHLYTICS_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
/// The most groups Crashlytics answers with at once.
const PAGE: &str = "100";
const BY_DAY: (&str, &str) = ("granularity", "TIME_GRANULARITY_DAY");

/// Why Crashlytics did not answer, so whoever connects it knows what to do.
#[derive(Debug)]
pub enum CrashlyticsError {
    /// The API is not switched on in this Google Cloud project.
    ApiOff { project: String },
    /// The service account may not read the app.
    NotAllowed(String),
    /// Firebase has no app with this ID.
    NoSuchApp,
    /// The text is no Firebase app ID.
    InvalidAppId,
    /// Google did not accept the access token (401): the key was deleted,
    /// the account disabled, or the token is no longer good.
    SignInRefused(String),
    /// Google refused the request for another reason.
    Refused(String),
    /// Google could not be reached or was busy; a later read may work.
    Unavailable(String),
}

impl CrashlyticsError {
    /// Whether the same request may work later without a change.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

impl std::error::Error for CrashlyticsError {}

impl std::fmt::Display for CrashlyticsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ApiOff { project } => write!(
                f,
                "The Firebase Crashlytics API is off in Google Cloud project {project}. Turn it on at \
                 https://console.cloud.google.com/apis/library/firebasecrashlytics.googleapis.com?project={project} \
                 and try again a few minutes later"
            ),
            Self::NotAllowed(reason) => write!(
                f,
                "The service account may not read Crashlytics. Give it the Firebase Crashlytics \
                 Viewer role in the app's Firebase project. Google says: {reason}"
            ),
            Self::NoSuchApp => f.write_str("Firebase has no app with this ID"),
            Self::InvalidAppId => f.write_str(
                "This is not a Firebase app ID, such as 1:1234567890:android:321abc456def7890",
            ),
            Self::SignInRefused(reason) | Self::Refused(reason) => {
                write!(f, "Crashlytics refused the request: {reason}")
            }
            Self::Unavailable(reason) => write!(f, "Crashlytics did not answer: {reason}"),
        }
    }
}

pub type CrashlyticsResult<T> = Result<T, CrashlyticsError>;

/// The parts of a Firebase app ID, `1:<project number>:<platform>:<hash>`.
fn parse_app_id(app_id: &str) -> Option<(&str, &str)> {
    let mut parts = app_id.split(':');
    let (_, project, platform, hash) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let known = digits(project)
        && matches!(platform, "android" | "ios")
        && !hash.is_empty()
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && parts.next().is_none();
    known.then_some((project, platform))
}

/// `android` or `ios` for a Firebase app ID, `None` for any other text.
pub fn app_platform(app_id: &str) -> Option<&str> {
    parse_app_id(app_id).map(|(_, platform)| platform)
}

/// A time to count over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// A version of the app and how it did over the asked time.
#[derive(Debug, Clone, PartialEq)]
pub struct VersionReport {
    /// Version name, such as `2.4.0`.
    pub name: String,
    /// Android version code or iOS build number.
    pub build: String,
    pub users: Option<i64>,
    pub sessions: Option<i64>,
    /// 0..1.
    pub crash_free_users: Option<f64>,
}

/// A version's users on each day, in UTC.
#[derive(Debug, Clone, PartialEq)]
pub struct VersionDays {
    pub name: String,
    pub build: String,
    pub users: BTreeMap<NaiveDate, i64>,
}

/// How the whole app did over some time.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AppReport {
    pub users: Option<i64>,
    /// 0..1.
    pub crash_free_users: Option<f64>,
}

/// What an issue is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Crash,
    Anr,
    /// An error the app caught and reported; it went on.
    NonFatal,
}

impl Kind {
    fn of(error_type: &str) -> Self {
        match error_type {
            "ANR" => Self::Anr,
            "NON_FATAL" => Self::NonFatal,
            _ => Self::Crash,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Crash => "crash",
            Self::Anr => "anr",
            Self::NonFatal => "non_fatal",
        }
    }
}

/// Which issues to list. An app can have far more caught errors than crashes,
/// so a list has one or the other and none pushes the other out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listed {
    CrashesAndAnrs,
    NonFatals,
}

impl Listed {
    fn query(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::CrashesAndAnrs => &[
                ("filter.issue.errorTypes", "FATAL"),
                ("filter.issue.errorTypes", "ANR"),
            ],
            Self::NonFatals => &[("filter.issue.errorTypes", "NON_FATAL")],
        }
    }
}

/// A crash, ANR or caught error of a version.
#[derive(Debug, Clone, PartialEq)]
pub struct IssueReport {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub kind: Kind,
    /// The version name it was first seen in.
    pub first_seen_version: Option<String>,
    pub last_seen_version: Option<String>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub users: Option<i64>,
    pub events: Option<i64>,
    pub url: Option<String>,
}

/// One Firebase app.
pub struct Crashlytics<'a> {
    http: &'a reqwest::Client,
    token: &'a str,
    app_id: &'a str,
    base: &'a str,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Metrics {
    start_time: Option<DateTime<Utc>>,
    end_time: Option<DateTime<Utc>>,
    total_users_count: Value,
    total_sessions_count: Value,
    impacted_users_count: Value,
    events_count: Value,
    crash_free_users_percentage: Option<f64>,
}

impl Metrics {
    /// The day it is about. Answers by day start with an entry for the whole
    /// time, which is no day.
    fn day(&self) -> Option<NaiveDate> {
        let start = self.start_time?;
        (self.end_time? - start <= chrono::Duration::days(1)).then(|| start.date_naive())
    }

    /// Part of the users no crash hit, 0 to 1. Google leaves a zero out of its
    /// answer, so a version that crashed for everyone has no percentage. The
    /// counts beside it tell that from a rate there is none of, by the formula
    /// Google documents: `(total - impacted) / total`.
    fn crash_free_users(&self) -> Option<f64> {
        if let Some(percentage) = self.crash_free_users_percentage {
            return Some(percentage / 100.0);
        }
        let total = int64(&self.total_users_count)?;
        let impacted = int64(&self.impacted_users_count)?;
        (total > 0 && impacted >= total).then_some(0.0)
    }

    fn app(&self) -> AppReport {
        AppReport {
            users: int64(&self.total_users_count),
            crash_free_users: self.crash_free_users(),
        }
    }
}

/// One entry for the whole time, or one for each day.
fn metrics(group: &Value) -> Vec<Metrics> {
    group["metrics"].as_array().map_or_default(|all| {
        all.iter()
            .filter_map(|each| serde_json::from_value(each.clone()).ok())
            .collect()
    })
}

fn groups(report: &Value) -> &[Value] {
    report["groups"].as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// The project Google says the API is off in. It is the service account's, not
/// the app's: that is where an account's requests are counted.
fn off_in(reason: &str) -> Option<&str> {
    let (_, rest) = reason.split_once(" in project ")?;
    rest.split_whitespace().next().filter(|id| !id.is_empty())
}

fn refusal(status: reqwest::StatusCode, body: &str, project: &str) -> CrashlyticsError {
    let reason = google_error_message(body);
    let api_off = body.contains("SERVICE_DISABLED") || reason.contains("has not been used");
    match status.as_u16() {
        403 if api_off => CrashlyticsError::ApiOff {
            project: off_in(&reason).unwrap_or(project).to_string(),
        },
        // A 401 is about who asks, not about what they may read: the key
        // was deleted, the account disabled, or the token is no longer good.
        // A role would not help.
        401 => CrashlyticsError::SignInRefused(format!(
            "Google did not accept the service account's sign-in (401). Its key may have been \
             deleted or the account disabled in Google Cloud; store a new key if so. Google says: {reason}"
        )),
        403 => CrashlyticsError::NotAllowed(reason),
        404 => CrashlyticsError::NoSuchApp,
        408 | 429 | 500..=599 => CrashlyticsError::Unavailable(format!("{status}: {reason}")),
        _ => CrashlyticsError::Refused(reason),
    }
}

impl<'a> Crashlytics<'a> {
    pub fn new(http: &'a reqwest::Client, token: &'a str, app_id: &'a str) -> Self {
        Self {
            http,
            token,
            app_id,
            base: base(),
        }
    }

    /// `projects/<number>/apps/<app ID>`.
    fn resource(&self) -> CrashlyticsResult<String> {
        let (project, _) = parse_app_id(self.app_id).ok_or(CrashlyticsError::InvalidAppId)?;
        Ok(format!("projects/{project}/apps/{}", self.app_id))
    }

    fn is_apple(&self) -> bool {
        app_platform(self.app_id) == Some("ios")
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> CrashlyticsResult<Value> {
        let (project, _) = parse_app_id(self.app_id).ok_or(CrashlyticsError::InvalidAppId)?;
        let unavailable =
            |error: reqwest::Error| CrashlyticsError::Unavailable(error.without_url().to_string());
        let response = self
            .http
            .get(format!("{}/{}/{path}", self.base, self.resource()?))
            .query(query)
            .bearer_auth(self.token)
            .send()
            .await
            .map_err(unavailable)?;
        let status = response.status();
        let body = response.text().await.map_err(unavailable)?;
        if !status.is_success() {
            return Err(refusal(status, &body, project));
        }
        serde_json::from_str(&body)
            .map_err(|error| CrashlyticsError::Refused(format!("unexpected answer: {error}")))
    }

    /// Google refuses a start without an end.
    async fn get_over(
        &self,
        path: &str,
        span: Span,
        query: &[(&str, &str)],
    ) -> CrashlyticsResult<Value> {
        let time = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Secs, true);
        let (start, end) = (time(span.start), time(span.end));
        let mut all = vec![
            ("filter.interval.startTime", start.as_str()),
            ("filter.interval.endTime", end.as_str()),
        ];
        all.extend(query);
        self.get(path, &all).await
    }

    async fn report(
        &self,
        name: &str,
        span: Span,
        query: &[(&str, &str)],
    ) -> CrashlyticsResult<Value> {
        let mut all = vec![("pageSize", PAGE)];
        all.extend(query);
        self.get_over(&format!("reports/{name}"), span, &all).await
    }

    /// The up to 20 newest versions people use. Test builds are left out: on
    /// Android these are the versions on the production track, else the ones
    /// with at least 500 users or 1% of them in the last 2 days. Crash-free
    /// rates of two versions compare only over the same time.
    pub async fn versions(&self, span: Span) -> CrashlyticsResult<Vec<VersionReport>> {
        let report = self.report("releaseVersions", span, &[]).await?;
        Ok(parse_versions(&report))
    }

    /// Every version with crashes or users, test builds too, up to 100 with
    /// the most events first.
    pub async fn all_versions(&self, span: Span) -> CrashlyticsResult<Vec<VersionReport>> {
        let report = self.report("topVersions", span, &[]).await?;
        Ok(parse_versions(&report))
    }

    /// The users of the same versions, a day at a time.
    pub async fn version_days(&self, span: Span) -> CrashlyticsResult<Vec<VersionDays>> {
        let report = self.report("releaseVersions", span, &[BY_DAY]).await?;
        Ok(parse_version_days(&report))
    }

    /// The users of all versions, test builds too, a day at a time.
    pub async fn all_version_days(&self, span: Span) -> CrashlyticsResult<Vec<VersionDays>> {
        let report = self.report("topVersions", span, &[BY_DAY]).await?;
        Ok(parse_version_days(&report))
    }

    /// The whole app over all of the asked time.
    pub async fn app(&self, span: Span) -> CrashlyticsResult<AppReport> {
        let report = self.report("appSummary", span, &[]).await?;
        Ok(groups(&report)
            .first()
            .and_then(|group| metrics(group).first().map(Metrics::app))
            .unwrap_or_default())
    }

    /// The whole app, a day at a time. Someone who updates counts in both
    /// versions that day, so versions add up to more users.
    pub async fn app_days(&self, span: Span) -> CrashlyticsResult<BTreeMap<NaiveDate, AppReport>> {
        let report = self.report("appSummary", span, &[BY_DAY]).await?;
        Ok(groups(&report)
            .iter()
            .take(1)
            .flat_map(metrics)
            .filter_map(|of| Some((of.day()?, of.app())))
            .collect())
    }

    /// The open issues of every version, up to 100.
    pub async fn top_issues(
        &self,
        span: Span,
        listed: Listed,
    ) -> CrashlyticsResult<Vec<IssueReport>> {
        let report = self.report("topIssues", span, listed.query()).await?;
        Ok(parse_issues(&report))
    }

    /// The issues of a version, such as `2.4.0 (141)`, up to 100.
    /// `returned` asks only for those closed before and back, which
    /// Crashlytics does not say on the issues themselves.
    pub async fn issues(
        &self,
        span: Span,
        version: &str,
        listed: Listed,
        returned: bool,
    ) -> CrashlyticsResult<Vec<IssueReport>> {
        let mut query = vec![("filter.version.displayNames", version)];
        query.extend(listed.query());
        if returned {
            query.push(("filter.issue.signals", "SIGNAL_REGRESSED"));
        }
        let report = self.report("topIssues", span, &query).await?;
        Ok(parse_issues(&report))
    }
}

fn version_of(group: &Value) -> Option<(String, String)> {
    let version = &group["version"];
    Some((
        version["displayVersion"].as_str()?.to_string(),
        version["buildVersion"].as_str()?.to_string(),
    ))
}

fn parse_versions(report: &Value) -> Vec<VersionReport> {
    groups(report)
        .iter()
        .filter_map(|group| {
            let (name, build) = version_of(group)?;
            let of = metrics(group).into_iter().next().unwrap_or_default();
            Some(VersionReport {
                name,
                build,
                users: int64(&of.total_users_count),
                sessions: int64(&of.total_sessions_count),
                crash_free_users: of.crash_free_users(),
            })
        })
        .collect()
}

fn users_by_day(group: &Value) -> BTreeMap<NaiveDate, i64> {
    metrics(group)
        .into_iter()
        .filter_map(|of| Some((of.day()?, int64(&of.total_users_count)?)))
        .collect()
}

fn parse_version_days(report: &Value) -> Vec<VersionDays> {
    groups(report)
        .iter()
        .filter_map(|group| {
            let (name, build) = version_of(group)?;
            Some(VersionDays {
                name,
                build,
                users: users_by_day(group),
            })
        })
        .collect()
}

fn parse_issues(report: &Value) -> Vec<IssueReport> {
    groups(report)
        .iter()
        .filter_map(|group| {
            let issue = &group["issue"];
            let of = metrics(group).into_iter().next().unwrap_or_default();
            Some(IssueReport {
                id: issue["id"].as_str()?.to_string(),
                title: text(&issue["title"]),
                subtitle: text(&issue["subtitle"]),
                kind: Kind::of(issue["errorType"].as_str().unwrap_or_default()),
                first_seen_version: issue["firstSeenVersion"].as_str().map(str::to_string),
                last_seen_version: issue["lastSeenVersion"].as_str().map(str::to_string),
                last_seen_at: issue["lastSeenTime"]
                    .as_str()
                    .and_then(|at| at.parse().ok()),
                users: int64(&of.impacted_users_count),
                events: int64(&of.events_count),
                url: issue["uri"].as_str().map(str::to_string),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers one request with `body` and gives back its request line.
    pub(super) async fn answer(
        status: &str,
        body: Value,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let reply = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.to_string().len()
        );
        let asked = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0; 8192];
            let read = socket.read(&mut buffer).await.unwrap();
            socket.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&buffer[..read])
                .lines()
                .next()
                .unwrap_or_default()
                .to_string()
        });
        (base, asked)
    }

    pub(super) fn app<'a>(http: &'a reqwest::Client, base: &'a str) -> Crashlytics<'a> {
        Crashlytics {
            http,
            token: "token",
            app_id: "1:42:android:abc",
            base,
        }
    }

    pub(super) fn span() -> Span {
        Span {
            start: "2026-12-22T00:00:00Z".parse().unwrap(),
            end: "2026-12-24T11:00:00Z".parse().unwrap(),
        }
    }

    #[tokio::test]
    async fn versions_carry_their_exact_build_and_missing_numbers_stay_missing() {
        let (base, asked) = answer(
            "200 OK",
            json!({"groups": [
                {"version": {"displayVersion": "2.4.0", "buildVersion": "141"},
                 "metrics": [{"totalUsersCount": "1780", "totalSessionsCount": "5210",
                              "crashFreeUsersPercentage": 99.5}]},
                {"version": {"displayVersion": "2.5.0", "buildVersion": "145"}},
                {"device": {"displayName": "Pixel"}}
            ]}),
        )
        .await;
        let http = reqwest::Client::new();
        let versions = app(&http, &base).versions(span()).await.unwrap();
        let version = |name: &str, build: &str| VersionReport {
            name: name.into(),
            build: build.into(),
            users: None,
            sessions: None,
            crash_free_users: None,
        };
        assert_eq!(
            versions,
            [
                VersionReport {
                    users: Some(1780),
                    sessions: Some(5210),
                    crash_free_users: Some(0.995),
                    ..version("2.4.0", "141")
                },
                version("2.5.0", "145"),
            ]
        );
        let asked = asked.await.unwrap();
        assert!(
            asked.starts_with("GET /projects/42/apps/1:42:android:abc/reports/releaseVersions?"),
            "{asked}"
        );
        assert!(asked.contains("interval.startTime") && asked.contains("interval.endTime"));
    }

    #[tokio::test]
    async fn the_entry_for_the_whole_time_is_no_day() {
        let entry = |start: &str, end: &str, users: Value| json!({"startTime": start, "endTime": end, "totalUsersCount": users});
        let (base, _) = answer(
            "200 OK",
            json!({"groups": [{
                "version": {"displayVersion": "2.4.0", "buildVersion": "141"},
                "metrics": [
                    entry("2026-12-22T00:00:00Z", "2026-12-24T11:00:00Z", json!("900")),
                    entry("2026-12-22T00:00:00Z", "2026-12-23T00:00:00Z", json!("300")),
                    entry("2026-12-23T00:00:00Z", "2026-12-24T00:00:00Z", Value::Null),
                    entry("2026-12-24T00:00:00Z", "2026-12-24T11:00:00Z", json!("700")),
                ]
            }]}),
        )
        .await;
        let http = reqwest::Client::new();
        let versions = app(&http, &base).version_days(span()).await.unwrap();
        let day = |text: &str| text.parse::<NaiveDate>().unwrap();
        assert_eq!(
            versions[0].users,
            BTreeMap::from([(day("2026-12-22"), 300), (day("2026-12-24"), 700)])
        );
    }

    #[tokio::test]
    async fn the_app_has_a_crash_free_rate_each_day() {
        let (base, _) = answer(
            "200 OK",
            json!({"groups": [{"metrics": [
                {"startTime": "2026-12-22T00:00:00Z", "endTime": "2026-12-24T11:00:00Z",
                 "totalUsersCount": "900", "crashFreeUsersPercentage": 99.0},
                {"startTime": "2026-12-22T00:00:00Z", "endTime": "2026-12-23T00:00:00Z",
                 "totalUsersCount": "300", "crashFreeUsersPercentage": 99.5},
            ]}]}),
        )
        .await;
        let http = reqwest::Client::new();
        assert_eq!(
            app(&http, &base).app_days(span()).await.unwrap(),
            BTreeMap::from([(
                "2026-12-22".parse().unwrap(),
                AppReport {
                    users: Some(300),
                    crash_free_users: Some(0.995),
                }
            )])
        );
    }

    #[tokio::test]
    async fn caught_errors_are_asked_for_apart_from_crashes() {
        let (base, asked) = answer(
            "200 OK",
            json!({"groups": [{"issue": {"id": "c", "errorType": "NON_FATAL"}}]}),
        )
        .await;
        let http = reqwest::Client::new();
        let issues = app(&http, &base)
            .top_issues(span(), Listed::NonFatals)
            .await
            .unwrap();
        assert_eq!(issues[0].kind, Kind::NonFatal);
        let asked = asked.await.unwrap();
        assert!(asked.contains("errorTypes=NON_FATAL"), "{asked}");
        assert!(!asked.contains("errorTypes=FATAL"), "{asked}");
    }

    #[tokio::test]
    async fn an_issue_says_where_it_was_first_seen() {
        let (base, asked) = answer(
            "200 OK",
            json!({"groups": [
                {"issue": {"id": "a", "title": "main.dart", "subtitle": "StateError",
                           "errorType": "FATAL", "firstSeenVersion": "2.4.0"},
                 "metrics": [{"impactedUsersCount": "9"}]},
                {"issue": {"id": "b", "errorType": "ANR", "firstSeenVersion": "2.1.0"}},
            ]}),
        )
        .await;
        let http = reqwest::Client::new();
        let issues = app(&http, &base)
            .issues(span(), "2.4.0 (141)", Listed::CrashesAndAnrs, true)
            .await
            .unwrap();
        let found: Vec<_> = issues
            .iter()
            .map(|issue| {
                (
                    issue.first_seen_version.as_deref(),
                    issue.kind.as_str(),
                    issue.users,
                )
            })
            .collect();
        assert_eq!(
            found,
            [
                (Some("2.4.0"), "crash", Some(9)),
                (Some("2.1.0"), "anr", None),
            ]
        );
        assert!(asked.await.unwrap().contains("signals=SIGNAL_REGRESSED"));
    }

    #[tokio::test]
    async fn a_refusal_says_what_to_do() {
        let cases = [
            (
                "403 Forbidden",
                "Firebase Crashlytics API has not been used in project 42 before or it is disabled.",
                "Turn it on at https://console.cloud.google.com/apis/library/firebasecrashlytics.googleapis.com?project=42",
            ),
            (
                "403 Forbidden",
                "The caller does not have permission",
                "Firebase Crashlytics Viewer role",
            ),
            (
                "404 Not Found",
                "Requested entity was not found.",
                "no app with this ID",
            ),
            (
                "401 Unauthorized",
                "Request had invalid authentication credentials.",
                "did not accept the service account's sign-in (401)",
            ),
        ];
        for (status, reason, expected) in cases {
            let (base, _) = answer(status, json!({"error": {"message": reason}})).await;
            let http = reqwest::Client::new();
            let error = app(&http, &base).versions(span()).await.unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!error.is_transient());
            // Only a missing permission is answered with the role to give.
            assert_eq!(
                error.to_string().contains("Viewer role"),
                reason.contains("permission"),
                "{error}"
            );
        }
        let (base, _) = answer("503 Service Unavailable", json!({})).await;
        let http = reqwest::Client::new();
        let error = app(&http, &base).versions(span()).await.unwrap_err();
        assert!(error.is_transient());
    }

    #[test]
    fn only_firebase_mobile_app_ids_name_a_platform() {
        assert_eq!(app_platform("1:42:android:0a1b"), Some("android"));
        assert_eq!(app_platform("1:42:ios:0a1b"), Some("ios"));
        for wrong in [
            "1:42:web:0a1b",
            "com.example.app",
            "1:x:ios:0a1b",
            "1:42:ios:a/b",
            "1:42:ios:a:b",
        ] {
            assert_eq!(app_platform(wrong), None, "{wrong}");
        }
    }
}
