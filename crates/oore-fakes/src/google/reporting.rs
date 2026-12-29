//! Android vitals: the Play Developer Reporting API v1beta1, written from
//! its reference and discovery document:
//!
//! - <https://developers.google.com/play/developer/reporting/reference/rest>
//! - <https://playdeveloperreporting.googleapis.com/$discovery/rest?version=v1beta1>
//!
//! Served: `vitals.crashrate` and `vitals.anrrate` (`get` for freshness and
//! `query`), and `vitals.errors.issues.search`.
//!
//! The stand-in does no arithmetic on vitals. A test seeds each row a query
//! should find: one for each day, set of dimensions and metric. A query
//! sliced by `versionCode` finds the rows seeded with a version code, and a
//! query without dimensions finds the rows seeded without one.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Timelike, Utc};
use serde_json::{Map, Value, json};

use super::oauth::Accounts;
use super::play::{quota_refusal, refusal};
use crate::common::{Shared, json};

pub const REPORTING_SCOPE: &str = "https://www.googleapis.com/auth/playdeveloperreporting";
/// "DAILY: metrics are aggregated in calendar date intervals. Due to
/// historical constraints, the only supported timezone is
/// `America/Los_Angeles`."
const DAILY_TIME_ZONE: &str = "America/Los_Angeles";
/// The dimensions of both metric sets and whether each is an int64. An
/// int64 dimension's value arrives in `int64Value`, a string's in
/// `stringValue`.
const DIMENSIONS: [(&str, bool); 18] = [
    ("apiLevel", false),
    ("versionCode", true),
    ("deviceModel", false),
    ("deviceBrand", false),
    ("deviceType", false),
    ("countryCode", false),
    ("deviceRamBucket", true),
    ("deviceSocMake", false),
    ("deviceSocModel", false),
    ("deviceCpuMake", false),
    ("deviceCpuModel", false),
    ("deviceGpuMake", false),
    ("deviceGpuModel", false),
    ("deviceGpuVersion", false),
    ("deviceVulkanVersion", false),
    ("deviceGlEsVersion", false),
    ("deviceScreenSize", false),
    ("deviceScreenDpi", false),
];

/// A metric set the stand-in serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetricSet {
    CrashRate,
    AnrRate,
}

impl MetricSet {
    fn named(resource: &str) -> Option<Self> {
        match resource {
            "crashRateMetricSet" => Some(Self::CrashRate),
            "anrRateMetricSet" => Some(Self::AnrRate),
            _ => None,
        }
    }

    fn resource(self) -> &'static str {
        match self {
            Self::CrashRate => "crashRateMetricSet",
            Self::AnrRate => "anrRateMetricSet",
        }
    }

    /// The set's supported metrics, as its reference lists them.
    fn metrics(self) -> [&'static str; 7] {
        match self {
            Self::CrashRate => [
                "crashRate",
                "crashRate7dUserWeighted",
                "crashRate28dUserWeighted",
                "userPerceivedCrashRate",
                "userPerceivedCrashRate7dUserWeighted",
                "userPerceivedCrashRate28dUserWeighted",
                "distinctUsers",
            ],
            Self::AnrRate => [
                "anrRate",
                "anrRate7dUserWeighted",
                "anrRate28dUserWeighted",
                "userPerceivedAnrRate",
                "userPerceivedAnrRate7dUserWeighted",
                "userPerceivedAnrRate28dUserWeighted",
                "distinctUsers",
            ],
        }
    }
}

/// The type of an error issue. A filter says `ANR` where an issue's `type`
/// says `APPLICATION_NOT_RESPONDING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    Crash,
    Anr,
    NonFatal,
}

impl IssueKind {
    fn wire(self) -> &'static str {
        match self {
            Self::Crash => "CRASH",
            Self::Anr => "APPLICATION_NOT_RESPONDING",
            Self::NonFatal => "NON_FATAL",
        }
    }

    fn in_filter(self) -> &'static str {
        match self {
            Self::Crash => "CRASH",
            Self::Anr => "ANR",
            Self::NonFatal => "NON_FATAL",
        }
    }
}

/// A group of error reports. The stand-in keeps each issue as one lump: all
/// its reports count as received in the hour of `last_report`.
#[derive(Debug, Clone, PartialEq)]
pub struct Issue {
    /// The last part of the issue's name, `apps/{package}/{id}`.
    pub id: String,
    pub kind: IssueKind,
    pub cause: String,
    pub location: String,
    pub reports: i64,
    pub users: i64,
    /// The app versions the issue occurred in.
    pub version_codes: Vec<i64>,
    /// The Android API levels the issue occurred on.
    pub api_levels: Vec<i64>,
    pub last_report: DateTime<Utc>,
    pub user_perceived: bool,
    /// Whether the app was in the foreground, for `appProcessState`.
    pub foreground: bool,
}

impl Issue {
    /// A user-perceived foreground crash with one report, to adjust.
    pub fn crash(id: &str, last_report: DateTime<Utc>) -> Self {
        Self {
            id: id.to_string(),
            kind: IssueKind::Crash,
            cause: "java.lang.IllegalStateException".to_string(),
            location: "com.example.MainActivity.onCreate".to_string(),
            reports: 1,
            users: 1,
            version_codes: vec![1],
            api_levels: vec![34],
            last_report,
            user_perceived: true,
            foreground: true,
        }
    }

    fn wire(&self, package: &str, samples: bool) -> Value {
        let hour = self
            .last_report
            .with_minute(0)
            .and_then(|time| time.with_second(0))
            .and_then(|time| time.with_nanosecond(0))
            .unwrap_or(self.last_report);
        let mut out = json!({
            "name": format!("apps/{package}/{}", self.id),
            "type": self.kind.wire(),
            "cause": self.cause,
            "location": self.location,
            // int64 fields are strings in Google's JSON.
            "errorReportCount": self.reports.to_string(),
            "distinctUsers": self.users.to_string(),
            "distinctUsersPercent": { "value": "0.01" },
            "lastErrorReportTime": hour.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
            "issueUri": format!(
                "https://play.google.com/console/developers/app/vitals/crashes/{}/details",
                self.id
            ),
        });
        for (name, field, values) in [
            (
                "firstAppVersion",
                "versionCode",
                self.version_codes.iter().min(),
            ),
            (
                "lastAppVersion",
                "versionCode",
                self.version_codes.iter().max(),
            ),
            ("firstOsVersion", "apiLevel", self.api_levels.iter().min()),
            ("lastOsVersion", "apiLevel", self.api_levels.iter().max()),
        ] {
            if let Some(value) = values {
                out[name] = json!({ field: value.to_string() });
            }
        }
        if samples {
            out["sampleErrorReports"] = json!([format!("apps/{package}/{}-report-1", self.id)]);
        }
        out
    }
}

#[derive(Debug, Clone)]
struct Row {
    day: NaiveDate,
    /// Dimension name and value.
    dimensions: BTreeMap<String, String>,
    /// Metric name and decimal value.
    metrics: BTreeMap<String, String>,
}

#[derive(Debug, Default)]
struct SetData {
    /// The latest day with data, where a test set it.
    latest_day: Option<NaiveDate>,
    rows: Vec<Row>,
}

impl SetData {
    /// The latest day with data: what the test said, else the newest row.
    fn latest_day(&self) -> Option<NaiveDate> {
        self.latest_day
            .or_else(|| self.rows.iter().map(|row| row.day).max())
    }
}

#[derive(Debug, Default)]
struct App {
    viewers: HashSet<String>,
    sets: HashMap<MetricSet, SetData>,
    issues: Vec<Issue>,
}

#[derive(Default)]
struct Inner {
    apps: HashMap<String, App>,
    quota_refusals: u32,
}

/// The vitals of a Play Console developer account's apps.
#[derive(Clone)]
pub struct Reporting {
    shared: Shared,
    accounts: Accounts,
    inner: Arc<Mutex<Inner>>,
}

fn invalid(message: &str) -> Response {
    refusal(400, "INVALID_ARGUMENT", "badRequest", message)
}

fn day(text: &str) -> NaiveDate {
    NaiveDate::parse_from_str(text, "%Y-%m-%d").expect("a day as YYYY-MM-DD")
}

impl Reporting {
    pub fn new(shared: &Shared, accounts: &Accounts) -> Self {
        Self {
            shared: shared.clone(),
            accounts: accounts.clone(),
            inner: Arc::default(),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/v1beta1/apps/{app}/{resource}", get(read).post(query))
            .with_state(self.clone())
    }

    fn app_mut<T>(&self, package: &str, change: impl FnOnce(&mut App) -> T) -> T {
        let mut inner = self.inner.lock().unwrap();
        change(inner.apps.entry(package.to_string()).or_default())
    }

    /// Adds an app without vitals. Seeding vitals adds the app too.
    pub fn add_app(&self, package: &str) {
        self.app_mut(package, |_| ());
    }

    /// Gives a service account the "View app information" permission the
    /// reference requires for every resource here.
    pub fn grant(&self, email: &str, package: &str) {
        self.app_mut(package, |app| {
            app.viewers.insert(email.to_string());
        });
    }

    pub fn revoke(&self, email: &str, package: &str) {
        self.app_mut(package, |app| {
            app.viewers.remove(email);
        });
    }

    /// Sets one metric of one row: the row of `day` (`YYYY-MM-DD`, a Pacific
    /// calendar day) for `version_code`, or the app-wide row without it.
    /// `value` is the decimal as Google would write it, such as `"0.0123"`.
    pub fn set_metric(
        &self,
        package: &str,
        set: MetricSet,
        day_text: &str,
        version_code: Option<i64>,
        metric: &str,
        value: &str,
    ) {
        let dimensions: Vec<(&str, String)> = version_code
            .map(|code| ("versionCode", code.to_string()))
            .into_iter()
            .collect();
        let dimensions: Vec<(&str, &str)> = dimensions
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect();
        self.set_row(package, set, day_text, &dimensions, &[(metric, value)]);
    }

    /// Sets metrics of the row of `day` with exactly these dimensions, for a
    /// query sliced by exactly them.
    pub fn set_row(
        &self,
        package: &str,
        set: MetricSet,
        day_text: &str,
        dimensions: &[(&str, &str)],
        metrics: &[(&str, &str)],
    ) {
        let day = day(day_text);
        let dimensions: BTreeMap<String, String> = dimensions
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect();
        self.app_mut(package, |app| {
            let rows = &mut app.sets.entry(set).or_default().rows;
            let at = rows
                .iter()
                .position(|row| row.day == day && row.dimensions == dimensions)
                .unwrap_or_else(|| {
                    rows.push(Row {
                        day,
                        dimensions,
                        metrics: BTreeMap::new(),
                    });
                    rows.len() - 1
                });
            for (metric, value) in metrics {
                rows[at]
                    .metrics
                    .insert(metric.to_string(), value.to_string());
            }
        });
    }

    /// The `userPerceivedCrashRate` of one version on one day.
    pub fn set_crash_rate(&self, package: &str, version_code: i64, day: &str, rate: f64) {
        self.set_metric(
            package,
            MetricSet::CrashRate,
            day,
            Some(version_code),
            "userPerceivedCrashRate",
            &rate.to_string(),
        );
    }

    /// Says which day is the latest with data, where it is not the newest
    /// seeded row: Google's daily data lags by a day or more.
    pub fn set_latest_day(&self, package: &str, set: MetricSet, day_text: &str) {
        let day = day(day_text);
        self.app_mut(package, |app| {
            app.sets.entry(set).or_default().latest_day = Some(day);
        });
    }

    pub fn add_issue(&self, package: &str, issue: Issue) {
        self.app_mut(package, |app| app.issues.push(issue));
    }

    /// Refuses the next `calls` reporting calls with 429
    /// `RESOURCE_EXHAUSTED`.
    pub fn exhaust_quota(&self, calls: u32) {
        self.inner.lock().unwrap().quota_refusals = calls;
    }

    /// Runs `run` on the app for a caller who may view it.
    ///
    /// Not documented: the answers for an app the account may not view (403
    /// here, in Google's usual wording) and for one that does not exist (404
    /// here).
    fn on_app<T>(
        &self,
        headers: &HeaderMap,
        package: &str,
        run: impl FnOnce(&App) -> Result<T, Response>,
    ) -> Result<T, Response> {
        let caller = self.accounts.authorize(headers, &[REPORTING_SCOPE])?;
        let mut inner = self.inner.lock().unwrap();
        if inner.quota_refusals > 0 {
            inner.quota_refusals -= 1;
            return Err(quota_refusal("playdeveloperreporting.googleapis.com"));
        }
        let Some(app) = inner.apps.get(package) else {
            return Err(refusal(
                404,
                "NOT_FOUND",
                "notFound",
                "Requested entity was not found.",
            ));
        };
        if !app.viewers.contains(&caller.email) {
            return Err(refusal(
                403,
                "PERMISSION_DENIED",
                "forbidden",
                "The caller does not have permission",
            ));
        }
        run(app)
    }
}

fn answer(result: Result<Value, Response>) -> Response {
    match result {
        Ok(body) => json(200, body),
        Err(refusal) => refusal,
    }
}

/// A `google.type.DateTime` of a request, checked for the alignment and the
/// time zone the API demands.
struct Moment {
    day: NaiveDate,
    hours: u32,
    zone: Option<String>,
}

/// Reads a `google.type.DateTime` given as field name and value.
///
/// A daily point: "the 'hours', 'minutes', 'seconds' and 'nanos' fields must
/// be unset", and the only time zone is `America/Los_Angeles`. An hourly
/// point: minutes and smaller unset, and "the time_zone can be left unset
/// (defaults to UTC) or set explicitly to "UTC". Setting any other
/// utc_offset or timezone id will result in a validation error."
fn moment(fields: &[(String, Value)], at: &str, daily: bool) -> Result<Moment, Response> {
    let mut parts: HashMap<&str, i64> = HashMap::new();
    let mut zone = None;
    for (name, value) in fields {
        match name.as_str() {
            "year" | "month" | "day" | "hours" | "minutes" | "seconds" | "nanos" => {
                let number = match value {
                    Value::Number(number) => number.as_i64(),
                    Value::String(text) => text.parse().ok(),
                    _ => None,
                };
                let Some(number) = number else {
                    return Err(invalid(&format!(
                        "Invalid value at '{at}.{name}' (TYPE_INT32), {value}"
                    )));
                };
                parts.insert(name.as_str(), number);
            }
            "timeZone.id" => zone = value.as_str().map(str::to_string),
            "timeZone.version" => {}
            "utcOffset" => {
                return Err(invalid(&format!(
                    "{at}: utc_offset is not supported, set a time zone id or leave it unset."
                )));
            }
            _ => {
                return Err(invalid(&format!(
                    "Invalid JSON payload received. Unknown name \"{name}\" at '{at}': Cannot find field."
                )));
            }
        }
    }
    let part = |name: &str| parts.get(name).copied().unwrap_or(0);
    let unaligned: &[&str] = if daily {
        &["hours", "minutes", "seconds", "nanos"]
    } else {
        &["minutes", "seconds", "nanos"]
    };
    if unaligned.iter().any(|name| part(name) != 0) {
        return Err(invalid(&format!(
            "{at} must be aligned to the aggregation period: {} must be unset.",
            unaligned.join(", ")
        )));
    }
    let wanted_zone = if daily { DAILY_TIME_ZONE } else { "UTC" };
    if zone.as_deref().is_some_and(|zone| zone != wanted_zone) {
        return Err(invalid(&format!(
            "{at}: the only supported time zone is {wanted_zone}."
        )));
    }
    let date = i32::try_from(part("year"))
        .ok()
        .and_then(|year| NaiveDate::from_ymd_opt(year, part("month") as u32, part("day") as u32));
    match (date, u32::try_from(part("hours"))) {
        (Some(day), Ok(hours @ 0..=23)) => Ok(Moment { day, hours, zone }),
        _ => Err(invalid(&format!("{at} is not a valid date and time."))),
    }
}

/// The fields of a JSON `google.type.DateTime`, flat, with `timeZone.id` as
/// one name.
fn flat_date_time(value: Option<&Value>, at: &str) -> Result<Vec<(String, Value)>, Response> {
    let Some(Value::Object(object)) = value else {
        return Err(invalid(&format!("{at} must be set.")));
    };
    let mut out = Vec::new();
    for (name, value) in object {
        match (name.as_str(), value) {
            ("timeZone", Value::Object(zone)) => {
                for (part, value) in zone {
                    out.push((format!("timeZone.{part}"), value.clone()));
                }
            }
            _ => out.push((name.clone(), value.clone())),
        }
    }
    Ok(out)
}

fn date_time_wire(day: NaiveDate, hours: Option<u32>) -> Value {
    let mut out = json!({ "year": day.year(), "month": day.month(), "day": day.day() });
    match hours {
        Some(hours) => {
            if hours > 0 {
                out["hours"] = json!(hours);
            }
            out["timeZone"] = json!({ "id": "UTC" });
        }
        None => out["timeZone"] = json!({ "id": DAILY_TIME_ZONE }),
    }
    out
}

/// One test of a filter: `field = value`, or a bare `field`.
#[derive(Debug, Clone, PartialEq)]
struct Term {
    field: String,
    value: Option<String>,
}

/// Reads the filters both methods take: equality tests joined by `AND` and
/// `OR` "following a conjunctive normal form (CNF), i.e., conjunctions of
/// disjunctions. The `OR` operator takes precedence over `AND` so the use of
/// parenthesis is not necessary". And: "The `OR` operator is only supported
/// to build disjunctions that apply to the same field". Each inner list of
/// the answer is one disjunction.
fn parse_filter(filter: &str) -> Result<Vec<Vec<Term>>, String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut chars = filter.chars().peekable();
    while let Some(&next) = chars.peek() {
        if next.is_whitespace() {
            chars.next();
        } else if matches!(next, '(' | ')' | '=') {
            tokens.push(next.to_string());
            chars.next();
        } else if next == '"' {
            chars.next();
            let mut text = String::from("\"");
            loop {
                match chars.next() {
                    Some('"') => break,
                    Some(c) => text.push(c),
                    None => return Err("unterminated string".to_string()),
                }
            }
            tokens.push(text);
        } else {
            let mut word = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_whitespace() || matches!(c, '(' | ')' | '=' | '"') {
                    break;
                }
                word.push(c);
                chars.next();
            }
            tokens.push(word);
        }
    }
    let mut clauses: Vec<Vec<Term>> = Vec::new();
    let mut at = 0;
    while at < tokens.len() {
        let grouped = tokens[at] == "(";
        if grouped {
            at += 1;
        }
        let mut clause: Vec<Term> = Vec::new();
        loop {
            let field = tokens.get(at).ok_or("a field name is missing")?.clone();
            let is_name = field.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            if !is_name || matches!(field.as_str(), "AND" | "OR") {
                return Err(format!("expected a field name, found '{field}'"));
            }
            at += 1;
            let value = if tokens.get(at).is_some_and(|token| token == "=") {
                let value = tokens
                    .get(at + 1)
                    .filter(|value| !matches!(value.as_str(), "(" | ")" | "=" | "AND" | "OR"))
                    .ok_or(format!("the value to compare {field} with is missing"))?;
                at += 2;
                Some(value.trim_start_matches('"').to_string())
            } else {
                None
            };
            if clause.first().is_some_and(|first| first.field != field) {
                return Err(
                    "OR is only supported between comparisons of the same field".to_string()
                );
            }
            clause.push(Term { field, value });
            if tokens.get(at).is_some_and(|token| token == "OR") {
                at += 1;
            } else {
                break;
            }
        }
        if grouped {
            if tokens.get(at).is_none_or(|token| token != ")") {
                return Err("a closing parenthesis is missing".to_string());
            }
            at += 1;
        }
        clauses.push(clause);
        match tokens.get(at).map(String::as_str) {
            None => break,
            Some("AND") if at + 1 < tokens.len() => at += 1,
            Some(other) => return Err(format!("unexpected '{other}'")),
        }
    }
    Ok(clauses)
}

fn bad_filter(problem: &str) -> Response {
    invalid(&format!("Invalid filter: {problem}."))
}

/// A page token: where the next page starts, tied to the request it came
/// from. "When paginating, all other parameters provided to the request must
/// match the call that provided the page token."
fn page_token(offset: usize, request: &str) -> String {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    request.hash(&mut hasher);
    URL_SAFE_NO_PAD.encode(format!("{offset}:{:x}", hasher.finish()))
}

fn page_start(token: Option<&str>, request: &str) -> Result<usize, Response> {
    let Some(token) = token.filter(|token| !token.is_empty()) else {
        return Ok(0);
    };
    URL_SAFE_NO_PAD
        .decode(token)
        .ok()
        .and_then(|raw| String::from_utf8(raw).ok())
        .and_then(|text| {
            let offset: usize = text.split_once(':')?.0.parse().ok()?;
            (page_token(offset, request) == token).then_some(offset)
        })
        .ok_or_else(|| invalid("Invalid page token."))
}

/// `vitals.crashrate.get` and `vitals.anrrate.get`, which tell how fresh the
/// data is, and `vitals.errors.issues.search`.
async fn read(
    State(reporting): State<Reporting>,
    Path((package, resource)): Path<(String, String)>,
    Query(params): Query<Vec<(String, String)>>,
    headers: HeaderMap,
) -> Response {
    if resource == "errorIssues:search" {
        return search_issues(&reporting, &package, &params, &headers);
    }
    let Some(set) = MetricSet::named(&resource) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    answer(reporting.on_app(&headers, &package, |app| {
        let mut out = json!({ "name": format!("apps/{package}/{}", set.resource()) });
        // "if the latest available timeline data point for a `DAILY`
        // aggregation period is `2021-06-23 00:00:00 America/Los_Angeles`,
        // the value of this field would be `2021-06-24 00:00:00
        // America/Los_Angeles`".
        //
        // Not documented: what an app without data gets. Here it gets no
        // freshness at all. The hourly entry is the end of the same Pacific
        // day in UTC, as if hourly data were no fresher.
        if let Some(latest) = app.sets.get(&set).and_then(SetData::latest_day) {
            let end = latest + Duration::days(1);
            out["freshnessInfo"] = json!({ "freshnesses": [
                { "aggregationPeriod": "HOURLY", "latestEndTime": date_time_wire(end, Some(8)) },
                { "aggregationPeriod": "DAILY", "latestEndTime": date_time_wire(end, None) },
            ]});
        }
        Ok(out)
    }))
}

/// `vitals.crashrate.query` and `vitals.anrrate.query`.
async fn query(
    State(reporting): State<Reporting>,
    Path((package, resource)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(set) = resource.strip_suffix(":query").and_then(MetricSet::named) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    answer(reporting.on_app(&headers, &package, |app| {
        let Ok(Value::Object(mut request)) = serde_json::from_slice::<Value>(&body) else {
            return Err(invalid("Invalid JSON payload received."));
        };
        const KNOWN: [&str; 7] = [
            "timelineSpec",
            "dimensions",
            "metrics",
            "filter",
            "pageSize",
            "pageToken",
            "userCohort",
        ];
        if let Some(name) = request.keys().find(|name| !KNOWN.contains(&name.as_str())) {
            return Err(invalid(&format!(
                "Invalid JSON payload received. Unknown name \"{name}\": Cannot find field."
            )));
        }
        let token = request
            .remove("pageToken")
            .and_then(|token| token.as_str().map(str::to_string));
        let fingerprint = Value::Object(request.clone()).to_string();
        let start_row = page_start(token.as_deref(), &fingerprint)?;

        // Not documented: what a query without a timeline answers. The field
        // is optional by the reference; the stand-in demands it.
        let Some(Value::Object(timeline)) = request.get("timelineSpec") else {
            return Err(invalid("timeline_spec must be set."));
        };
        let daily = match timeline.get("aggregationPeriod").and_then(Value::as_str) {
            Some("DAILY") => true,
            Some("HOURLY") => false,
            _ => {
                return Err(invalid(
                    "timeline_spec.aggregation_period must be DAILY or HOURLY for this metric set.",
                ));
            }
        };
        let start = moment(
            &flat_date_time(timeline.get("startTime"), "timeline_spec.start_time")?,
            "timeline_spec.start_time",
            daily,
        )?;
        let end = moment(
            &flat_date_time(timeline.get("endTime"), "timeline_spec.end_time")?,
            "timeline_spec.end_time",
            daily,
        )?;
        // "The timezone of the end point must match the timezone of the
        // start point."
        if start.zone != end.zone {
            return Err(invalid(
                "The timezone of the end point must match the timezone of the start point.",
            ));
        }
        if (end.day, end.hours) <= (start.day, start.hours) {
            return Err(invalid("timeline_spec.end_time must be after start_time."));
        }
        let data = app.sets.get(&set);
        // Freshness is "the latest available time that can be requested in a
        // TimelineSpec".
        if daily
            && let Some(latest) = data.and_then(SetData::latest_day)
            && end.day > latest + Duration::days(1)
        {
            return Err(invalid(
                "timeline_spec.end_time is after the latest end time for which data is available; see the metric set's freshness_info.",
            ));
        }

        let names = |field: &str| -> Result<Vec<String>, Response> {
            match request.get(field) {
                None | Some(Value::Null) => Ok(Vec::new()),
                Some(Value::Array(names)) => names
                    .iter()
                    .map(|name| name.as_str().map(str::to_string))
                    .collect::<Option<Vec<String>>>()
                    .ok_or_else(|| invalid(&format!("Invalid value at '{field}' (TYPE_STRING)"))),
                Some(_) => Err(invalid(&format!("Invalid value at '{field}' (TYPE_STRING)"))),
            }
        };
        let metrics = names("metrics")?;
        // Not documented: the reference calls `metrics` optional and does not
        // say what a query without any answers.
        if metrics.is_empty() {
            return Err(invalid("At least one metric must be requested."));
        }
        if let Some(unknown) = metrics.iter().find(|name| !set.metrics().contains(&name.as_str())) {
            return Err(invalid(&format!("Unsupported metric: {unknown}.")));
        }
        let dimensions = names("dimensions")?;
        let is_int64 = |name: &str| {
            DIMENSIONS
                .iter()
                .find(|(known, _)| *known == name)
                .map(|(_, int64)| *int64)
        };
        if let Some(unknown) = dimensions.iter().find(|name| is_int64(name).is_none()) {
            return Err(invalid(&format!("Unsupported dimension: {unknown}.")));
        }
        let filter = match request.get("filter").and_then(Value::as_str) {
            Some(filter) if !filter.trim().is_empty() => {
                parse_filter(filter).map_err(|problem| bad_filter(&problem))?
            }
            _ => Vec::new(),
        };
        for term in filter.iter().flatten() {
            if is_int64(&term.field).is_none() || term.value.is_none() {
                return Err(bad_filter(&format!(
                    "{} is not a dimension compared for equality",
                    term.field
                )));
            }
            if !dimensions.contains(&term.field) {
                return Err(refusal(
                    501,
                    "UNIMPLEMENTED",
                    "notImplemented",
                    "The stand-in filters only on dimensions the query is sliced by.",
                ));
            }
        }
        match request.get("userCohort").and_then(Value::as_str) {
            None | Some("USER_COHORT_UNSPECIFIED" | "OS_PUBLIC" | "OS_BETA" | "APP_TESTERS") => {}
            Some(other) => {
                return Err(invalid(&format!("Invalid value at 'user_cohort', \"{other}\"")));
            }
        }
        // "If unspecified, at most 1000 rows will be returned. The maximum
        // value is 10,000; values above 10,000 will be coerced to 10,000."
        let page_size = match request.get("pageSize").map(Value::as_i64) {
            None | Some(Some(0)) => 1000,
            Some(Some(size @ 1..)) => size.min(10_000) as usize,
            Some(_) => return Err(invalid("page_size must not be negative.")),
        };

        // The stand-in holds daily data for the default cohort only.
        let cohort = request.get("userCohort").and_then(Value::as_str);
        let default_cohort = matches!(cohort, None | Some("USER_COHORT_UNSPECIFIED" | "OS_PUBLIC"));
        let mut rows: Vec<&Row> = data
            .filter(|_| daily && default_cohort)
            .map(|data| data.rows.iter().collect())
            .unwrap_or_default();
        rows.retain(|row| {
            row.day >= start.day
                && row.day < end.day
                && row.dimensions.len() == dimensions.len()
                && dimensions.iter().all(|name| row.dimensions.contains_key(name))
                && metrics.iter().any(|metric| row.metrics.contains_key(metric))
                && filter.iter().all(|clause| {
                    clause
                        .iter()
                        .any(|term| row.dimensions.get(&term.field) == term.value.as_ref())
                })
        });
        rows.sort_by(|a, b| (a.day, &a.dimensions).cmp(&(b.day, &b.dimensions)));
        let page: Vec<Value> = rows
            .iter()
            .skip(start_row)
            .take(page_size)
            .map(|row| {
                let mut out = json!({
                    "aggregationPeriod": "DAILY",
                    "startTime": date_time_wire(row.day, None),
                });
                if !dimensions.is_empty() {
                    let values: Vec<Value> = dimensions
                        .iter()
                        .map(|name| {
                            let value = &row.dimensions[name];
                            // int64 values are strings in Google's JSON.
                            let field = match is_int64(name) {
                                Some(true) => "int64Value",
                                _ => "stringValue",
                            };
                            json!({ "dimension": name, field: value })
                        })
                        .collect();
                    out["dimensions"] = json!(values);
                }
                let values: Vec<Value> = metrics
                    .iter()
                    .filter_map(|name| {
                        let value = row.metrics.get(name)?;
                        Some(json!({ "metric": name, "decimalValue": { "value": value } }))
                    })
                    .collect();
                out["metrics"] = json!(values);
                out
            })
            .collect();
        let mut out = Map::new();
        // An empty list is left out, as protobuf's JSON does.
        if !page.is_empty() {
            out.insert("rows".into(), json!(page));
        }
        if start_row + page_size < rows.len() {
            let next = page_token(start_row + page_size, &fingerprint);
            out.insert("nextPageToken".into(), json!(next));
        }
        Ok(Value::Object(out))
    }))
}

/// `vitals.errors.issues.search`:
/// <https://developers.google.com/play/developer/reporting/reference/rest/v1beta1/vitals.errors.issues/search>.
fn search_issues(
    reporting: &Reporting,
    package: &str,
    params: &[(String, String)],
    headers: &HeaderMap,
) -> Response {
    let now = reporting.shared.clock.now_utc();
    answer(reporting.on_app(headers, package, |app| {
        let mut start_fields = Vec::new();
        let mut end_fields = Vec::new();
        let mut filter = Vec::new();
        let mut order = ("errorReportCount".to_string(), true);
        let mut page_size = 50;
        let mut token = None;
        let mut samples = false;
        let mut fingerprint = String::new();
        for (name, value) in params {
            if name != "pageToken" {
                fingerprint.push_str(&format!("{name}={value}&"));
            }
            if let Some(field) = name.strip_prefix("interval.startTime.") {
                start_fields.push((field.to_string(), json!(value)));
            } else if let Some(field) = name.strip_prefix("interval.endTime.") {
                end_fields.push((field.to_string(), json!(value)));
            } else {
                match name.as_str() {
                    "filter" if value.trim().is_empty() => {}
                    "filter" => {
                        filter = parse_filter(value).map_err(|problem| bad_filter(&problem))?;
                    }
                    // "Format: A field and an operation, e.g.,
                    // `errorReportCount desc`".
                    "orderBy" => {
                        let mut words = value.split_whitespace();
                        order = match (words.next(), words.next(), words.next()) {
                            (Some(field @ ("errorReportCount" | "distinctUsers")), direction, None)
                                if matches!(direction, None | Some("asc" | "desc")) =>
                            {
                                (field.to_string(), direction != Some("asc"))
                            }
                            _ => return Err(invalid(&format!("Invalid order_by: '{value}'."))),
                        };
                    }
                    // "If unspecified, at most 50 error issues will be
                    // returned. The maximum value is 1000; values above 1000
                    // will be coerced to 1000."
                    "pageSize" => {
                        page_size = match value.parse::<i64>() {
                            Ok(0) => 50,
                            Ok(size @ 1..) => size.min(1000) as usize,
                            _ => return Err(invalid("page_size must not be negative.")),
                        };
                    }
                    "pageToken" => token = Some(value.as_str()),
                    // "currently only 0 and 1 are supported."
                    "sampleErrorReportLimit" => match value.as_str() {
                        "0" => {}
                        "1" => samples = true,
                        _ => {
                            return Err(invalid("sample_error_report_limit must be 0 or 1."));
                        }
                    },
                    "alt" | "fields" | "key" | "prettyPrint" | "quotaUser" => {}
                    _ => {
                        return Err(invalid(&format!(
                            "Invalid JSON payload received. Unknown name \"{name}\": Cannot bind query parameter."
                        )));
                    }
                }
            }
        }
        // "Both start and end must be hour-aligned and use UTC as timezone
        // (or be empty, in which case UTC will be used too). ... If
        // unspecified, the default interval of the last 24 hours will be
        // used."
        let instant = |fields: &[(String, Value)], at: &str| -> Result<DateTime<Utc>, Response> {
            let moment = moment(fields, at, false)?;
            let time = moment.day.and_hms_opt(moment.hours, 0, 0).unwrap_or_default();
            Ok(Utc.from_utc_datetime(&time))
        };
        let (start, end) = match (start_fields.is_empty(), end_fields.is_empty()) {
            (true, true) => (now - Duration::hours(24), now),
            (false, false) => (
                instant(&start_fields, "interval.start_time")?,
                instant(&end_fields, "interval.end_time")?,
            ),
            _ => {
                return Err(invalid(
                    "interval.start_time and interval.end_time must both be set.",
                ));
            }
        };
        if end <= start {
            return Err(invalid("interval.end_time must be after interval.start_time."));
        }
        let number = |term: &Term| term.value.as_deref().and_then(|value| value.parse::<i64>().ok());
        for term in filter.iter().flatten() {
            let fine = match (term.field.as_str(), term.value.as_deref()) {
                ("isUserPerceived", None) => true,
                ("errorIssueType", Some("CRASH" | "ANR" | "NON_FATAL")) => true,
                ("appProcessState", Some("FOREGROUND" | "BACKGROUND")) => true,
                ("apiLevel" | "versionCode", Some(_)) => number(term).is_some(),
                ("deviceModel" | "deviceBrand" | "deviceType", Some(_)) => true,
                _ => false,
            };
            if !fine {
                return Err(bad_filter(&format!("'{}' cannot be used this way", term.field)));
            }
        }
        // The stand-in keeps no devices: a device test matches every issue.
        let matches = |issue: &Issue, term: &Term| match term.field.as_str() {
            "isUserPerceived" => issue.user_perceived,
            "errorIssueType" => term.value.as_deref() == Some(issue.kind.in_filter()),
            "appProcessState" => (term.value.as_deref() == Some("FOREGROUND")) == issue.foreground,
            "apiLevel" => number(term).is_some_and(|level| issue.api_levels.contains(&level)),
            "versionCode" => number(term).is_some_and(|code| issue.version_codes.contains(&code)),
            _ => true,
        };
        let mut found: Vec<&Issue> = app
            .issues
            .iter()
            .filter(|issue| issue.last_report >= start && issue.last_report < end)
            .filter(|issue| {
                filter
                    .iter()
                    .all(|clause| clause.iter().any(|term| matches(issue, term)))
            })
            .collect();
        // Not documented: the order without `orderBy`. Here it is by reports,
        // most first.
        found.sort_by_key(|issue| {
            let key = if order.0 == "distinctUsers" {
                issue.users
            } else {
                issue.reports
            };
            if order.1 { -key } else { key }
        });
        let start_at = page_start(token, &fingerprint)?;
        let page: Vec<Value> = found
            .iter()
            .skip(start_at)
            .take(page_size)
            .map(|issue| issue.wire(package, samples))
            .collect();
        let mut out = Map::new();
        if !page.is_empty() {
            out.insert("errorIssues".into(), json!(page));
        }
        if start_at + page_size < found.len() {
            let next = page_token(start_at + page_size, &fingerprint);
            out.insert("nextPageToken".into(), json!(next));
        }
        Ok(Value::Object(out))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn term(field: &str, value: Option<&str>) -> Term {
        Term {
            field: field.to_string(),
            value: value.map(str::to_string),
        }
    }

    #[test]
    fn a_filter_is_a_conjunction_of_disjunctions_over_one_field() {
        let parsed =
            parse_filter("(errorIssueType = CRASH OR errorIssueType = ANR) AND isUserPerceived");
        assert_eq!(
            parsed,
            Ok(vec![
                vec![
                    term("errorIssueType", Some("CRASH")),
                    term("errorIssueType", Some("ANR"))
                ],
                vec![term("isUserPerceived", None)],
            ])
        );
        let unparenthesized =
            parse_filter("versionCode = 123 AND deviceModel = \"google/coral\" OR deviceModel = x");
        assert_eq!(unparenthesized.map(|clauses| clauses.len()), Ok(2));
        assert!(parse_filter("versionCode = 123 OR errorIssueType = ANR").is_err());
        assert!(parse_filter("versionCode =").is_err());
        assert!(parse_filter("versionCode = 1 AND").is_err());
    }
}
