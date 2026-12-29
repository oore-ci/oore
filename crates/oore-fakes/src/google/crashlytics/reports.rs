//! `projects.apps.reports`, as in
//! <https://firebase.google.com/docs/reference/crashlytics/rest/v1alpha/projects.apps.reports/get>,
//! and the filters it shares with `events.list`.
//!
//! The reference names no report. `topIssues`, `topVariants`, `topVersions`,
//! `topOperatingSystems`, `topAndroidDevices` and `topAppleDevices` are the
//! ones Google's own `firebase-tools` documents
//! (<https://github.com/firebase/firebase-tools/blob/master/src/mcp/resources/guides/crashlytics_reports.ts>).
//! `releaseVersions` and `appSummary` are in no public document: the real
//! service lists them, and the stand-in answers them as this project saw
//! them answered for a real app.

use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};

use axum::response::Response;
use chrono::{DateTime, Duration, DurationRound, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use super::super::firebase::{
    App, Platform, invalid_argument, not_found, not_modelled, one, page_token, read_page_token,
};
use super::{
    ErrorType, Inner, RETENTION_DAYS, Signal, State, StoredEvent, StoredIssue, StoredSession,
    Version,
};

/// "This token is valid for 10 minutes".
const TOKEN_LIFE_SECS: i64 = 600;
/// "The maximum value is 100; values above 100 will be coerced to 100. If
/// omitted, defaults to 25."
const PAGE_DEFAULT: usize = 25;
const PAGE_MAX: usize = 100;
/// Not documented: the real `releaseVersions` describes itself as the 20
/// newest versions in use.
const RELEASE_VERSIONS: usize = 20;

/// The query parameters of `ReportFilters` and `EventFilters`.
pub(super) const FILTER_PARAMETERS: [&str; 13] = [
    "filter.interval.startTime",
    "filter.interval.endTime",
    "filter.version.displayNames",
    "filter.issue.id",
    "filter.issue.variantId",
    "filter.issue.errorTypes",
    "filter.issue.signals",
    "filter.issue.state",
    "filter.issue.states",
    "filter.issue.content",
    "filter.operatingSystem.displayNames",
    "filter.device.displayNames",
    "filter.device.formFactors",
];
const FORM_FACTORS: [&str; 6] = [
    "FORM_FACTOR_UNSPECIFIED",
    "PHONE",
    "TABLET",
    "DESKTOP",
    "TV",
    "WATCH",
];

pub(super) fn time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Which events count. "Multiple conditions for the same field are combined
/// in an 'OR' expression and different fields are combined with 'AND'."
pub(super) struct Filters {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    versions: Vec<String>,
    pub issue_id: Option<String>,
    variant_id: Option<String>,
    error_types: Vec<ErrorType>,
    signals: Vec<Signal>,
    states: Vec<State>,
    content: Option<String>,
    systems: Vec<String>,
    devices: Vec<String>,
    form_factors: Vec<String>,
}

fn many<'a>(query: &'a [(String, String)], name: &'a str) -> impl Iterator<Item = &'a str> {
    query
        .iter()
        .filter(move |(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn enums<T>(
    query: &[(String, String)],
    name: &str,
    unspecified: &str,
    parse: impl Fn(&str) -> Option<T>,
) -> Result<Vec<T>, Response> {
    many(query, name)
        .filter(|raw| *raw != unspecified)
        .map(|raw| {
            parse(raw)
                .ok_or_else(|| invalid_argument(&format!("Invalid value at '{name}', \"{raw}\"")))
        })
        .collect()
}

fn timestamp(query: &[(String, String)], name: &str) -> Result<Option<DateTime<Utc>>, Response> {
    let Some(raw) = one(query, name) else {
        return Ok(None);
    };
    DateTime::parse_from_rfc3339(raw)
        .map(|at| Some(at.with_timezone(&Utc)))
        .map_err(|_| {
            invalid_argument(&format!(
                "Invalid value at '{name}' (type.googleapis.com/google.protobuf.Timestamp), \"{raw}\""
            ))
        })
}

fn midnight(at: DateTime<Utc>) -> DateTime<Utc> {
    at.duration_trunc(Duration::days(1)).unwrap_or(at)
}

impl Filters {
    pub(super) fn read(query: &[(String, String)], now: DateTime<Utc>) -> Result<Self, Response> {
        let start = timestamp(query, "filter.interval.startTime")?;
        let end = timestamp(query, "filter.interval.endTime")?;
        let (start, end) = match (start, end) {
            // "The default interval for all reports is the previous 7 days."
            (None, None) => (now - Duration::days(7), now),
            (Some(start), Some(end)) => (start, end),
            // The reference calls both ends optional. The real service
            // refuses a start without an end, as this project saw. Not
            // documented: an end without a start, which is refused alike.
            _ => {
                return Err(invalid_argument(
                    "Invalid interval: start_time and end_time must be set together",
                ));
            }
        };
        if start > end {
            return Err(invalid_argument(
                "Invalid interval: start_time must not be after end_time",
            ));
        }
        // "Valid values are from 90 calendar days ago to the current time."
        // Not documented: that a start before that is refused and not cut,
        // and what an end after now does. The stand-in takes such an end.
        if start < midnight(now - Duration::days(RETENTION_DAYS)) {
            return Err(invalid_argument(
                "Invalid interval: start_time must be within the last 90 days",
            ));
        }
        let text = |name: &str| one(query, name).filter(|value| !value.is_empty());
        let mut states = enums(
            query,
            "filter.issue.states",
            "STATE_UNSPECIFIED",
            State::parse,
        )?;
        // "Deprecated: Prefer `states` field."
        states.extend(enums(
            query,
            "filter.issue.state",
            "STATE_UNSPECIFIED",
            State::parse,
        )?);
        let form_factors: Vec<String> = many(query, "filter.device.formFactors")
            .map(str::to_string)
            .collect();
        if let Some(unknown) = form_factors
            .iter()
            .find(|factor| !FORM_FACTORS.contains(&factor.as_str()))
        {
            return Err(invalid_argument(&format!(
                "Invalid value at 'filter.device.formFactors', \"{unknown}\""
            )));
        }
        let names = |name: &'static str| many(query, name).map(str::to_string).collect();
        Ok(Self {
            start,
            end,
            versions: names("filter.version.displayNames"),
            issue_id: text("filter.issue.id").map(str::to_string),
            variant_id: text("filter.issue.variantId").map(str::to_string),
            error_types: enums(
                query,
                "filter.issue.errorTypes",
                "ERROR_TYPE_UNSPECIFIED",
                ErrorType::parse,
            )?,
            signals: enums(
                query,
                "filter.issue.signals",
                "SIGNAL_UNSPECIFIED",
                Signal::parse,
            )?,
            states,
            content: text("filter.issue.content").map(str::to_lowercase),
            systems: names("filter.operatingSystem.displayNames"),
            devices: names("filter.device.displayNames"),
            form_factors,
        })
    }

    fn within(&self, at: DateTime<Utc>) -> bool {
        self.start <= at && at < self.end
    }

    /// The version, system and device filters, which a session has too.
    fn takes_place(&self, version: &Version, system: &super::Os, device: &super::Device) -> bool {
        // `"Android (11)"`, or `"Android"` for every version of it.
        let named = |wanted: &[String], full: String, short: &str| {
            wanted.is_empty() || wanted.iter().any(|name| *name == full || name == short)
        };
        (self.versions.is_empty() || self.versions.contains(&version.display_name()))
            && named(&self.systems, system.display_name(), &system.os)
            && named(&self.devices, device.display_name(), &device.manufacturer)
            && (self.form_factors.is_empty() || self.form_factors.contains(&device.form_factor))
    }

    /// Whether an event counts. The state, signals and content of its issue
    /// count for `topIssues` alone ("ignored on other reports and
    /// `ListEvents`").
    pub(super) fn takes(&self, event: &StoredEvent, issue: &StoredIssue) -> bool {
        self.within(event.at)
            && self.takes_place(&event.version, &event.os, &event.device)
            && self.issue_id.as_ref().is_none_or(|id| *id == event.issue)
            && self
                .variant_id
                .as_ref()
                .is_none_or(|id| *id == event.variant)
            && (self.error_types.is_empty() || self.error_types.contains(&issue.seed.error_type))
    }

    fn takes_session(&self, session: &StoredSession) -> bool {
        self.within(session.at) && self.takes_place(&session.version, &session.os, &session.device)
    }

    /// "If omitted on `topIssues`: mobile apps default to `OPEN` issues only".
    fn takes_top_issue(&self, issue: &StoredIssue) -> bool {
        let state = if self.states.is_empty() {
            issue.state == State::Open
        } else {
            self.states.contains(&issue.state)
        };
        // Not documented: whether the title is matched in any case.
        let content = self.content.as_ref().is_none_or(|part| {
            issue.seed.title.to_lowercase().contains(part)
                || issue.seed.subtitle.to_lowercase().contains(part)
        });
        let signals = self.signals.is_empty()
            || self
                .signals
                .iter()
                .any(|signal| issue.signals.contains(signal));
        state && content && signals
    }

    fn names_an_issue(&self) -> bool {
        self.issue_id.is_some() || self.variant_id.is_some() || !self.error_types.is_empty()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    TopIssues,
    TopVariants,
    TopVersions,
    ReleaseVersions,
    TopOperatingSystems,
    TopAndroidDevices,
    TopAppleDevices,
    AppSummary,
}

struct Spec {
    id: &'static str,
    display_name: &'static str,
    usage: &'static str,
    kind: Kind,
}

/// The usage texts of the documented reports are the ones `firebase-tools`
/// gives. The last two are the stand-in's own words.
const REPORTS: [Spec; 8] = [
    Spec {
        id: "topIssues",
        display_name: "Top Issues",
        usage: "Counts events and distinct impacted users, grouped by issue.\nIssue groups are sorted by event count, in descending order.",
        kind: Kind::TopIssues,
    },
    Spec {
        id: "topVariants",
        display_name: "Top Variants",
        usage: "Counts events and distinct impacted users, grouped by issue variant.\nIssue variant groups are sorted by event count, in descending order.\nAn issue filter including an issue id is required.",
        kind: Kind::TopVariants,
    },
    Spec {
        id: "topVersions",
        display_name: "Top Versions",
        usage: "Counts events, grouped by app version.\nVersions are sorted by event count, in descending order.",
        kind: Kind::TopVersions,
    },
    Spec {
        id: "topOperatingSystems",
        display_name: "Top Operating Systems",
        usage: "Counts events, grouped by device operating systems and their versions.\nOperating systems are sorted by event count, in descending order.",
        kind: Kind::TopOperatingSystems,
    },
    Spec {
        id: "topAndroidDevices",
        display_name: "Top Android Devices",
        usage: "Counts events, grouped by android device.\nDevices are sorted by event count, in descending order.",
        kind: Kind::TopAndroidDevices,
    },
    Spec {
        id: "topAppleDevices",
        display_name: "Top Apple Devices",
        usage: "Counts events, grouped by operating system and Apple device.\nDevices are sorted by event count, in descending order.",
        kind: Kind::TopAppleDevices,
    },
    Spec {
        id: "releaseVersions",
        display_name: "Release Versions",
        usage: "Counts events, users and sessions, grouped by app version, for the newest released versions in use.",
        kind: Kind::ReleaseVersions,
    },
    Spec {
        id: "appSummary",
        display_name: "App Summary",
        usage: "Counts events, users and sessions of the whole app.",
        kind: Kind::AppSummary,
    },
];

/// "Mobile apps have one of the following reports available, depending on
/// the platform."
fn available(spec: &Spec, app: &App) -> bool {
    match spec.kind {
        Kind::TopAndroidDevices => app.platform == Platform::Android,
        Kind::TopAppleDevices => app.platform == Platform::Ios,
        _ => true,
    }
}

fn basic(spec: &Spec, app: &App) -> Value {
    json!({
        "name": format!("{}/reports/{}", super::app_name(app), spec.id),
        "displayName": spec.display_name,
        "usage": spec.usage,
    })
}

/// `reports.list`: "The response will always include all of the available
/// reports", with "their names and usage instructions" and no results.
pub(super) fn list(app: &App) -> Value {
    let reports: Vec<Value> = REPORTS
        .iter()
        .filter(|spec| available(spec, app))
        .map(|spec| basic(spec, app))
        .collect();
    json!({ "reports": reports })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Grain {
    None,
    Hour,
    Day,
}

/// The intervals a group has numbers for. Without a grain it is "a single
/// data point for the complete interval". With one, the real service sends
/// the complete interval first and then each hour or UTC day, cut to the
/// interval: this project saw it for days. Not documented.
fn spans(filters: &Filters, grain: Grain) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut all = vec![(filters.start, filters.end)];
    let step = match grain {
        Grain::None => return all,
        Grain::Hour => Duration::hours(1),
        Grain::Day => Duration::days(1),
    };
    let mut from = filters.start;
    while from < filters.end {
        let next = (from.duration_trunc(step).unwrap_or(from) + step).min(filters.end);
        all.push((from, next));
        from = next;
    }
    all
}

/// A count as Google's JSON writes an `int64`: a string, and nothing at all
/// for zero (<https://protobuf.dev/programming-guides/json/>).
fn count(value: usize) -> Value {
    if value == 0 {
        Value::Null
    } else {
        Value::String(value.to_string())
    }
}

/// `IntervalMetrics`: "(total_users_count - impacted_users_count) /
/// total_users_count * 100" and the same for sessions.
fn crash_free(total: usize, impacted: usize) -> Value {
    if total == 0 || impacted >= total {
        return Value::Null;
    }
    let percent = (total - impacted) as f64 / total as f64 * 100.0;
    json!((percent * 10_000.0).round() / 10_000.0)
}

/// The events of a group and, where the report counts everyone who used the
/// app, their sessions.
struct Group<'a> {
    of: Map<String, Value>,
    events: Vec<&'a StoredEvent>,
    sessions: Option<Vec<&'a StoredSession>>,
}

impl Group<'_> {
    fn metrics(&self, spans: &[(DateTime<Utc>, DateTime<Utc>)]) -> Vec<Value> {
        spans
            .iter()
            .map(|(start, end)| {
                let within = |at: DateTime<Utc>| *start <= at && at < *end;
                let events: Vec<_> = self.events.iter().filter(|e| within(e.at)).collect();
                let users: HashSet<_> = events.iter().map(|e| &e.installation).collect();
                let crashed: HashSet<_> = events.iter().map(|e| &e.session).collect();
                let mut entry = json!({
                    "startTime": time(*start),
                    "endTime": time(*end),
                    "eventsCount": count(events.len()),
                    "impactedUsersCount": count(users.len()),
                    "impactedSessionsCount": count(crashed.len()),
                    "sessionsCount": count(crashed.len()),
                });
                if let Some(sessions) = &self.sessions {
                    let sessions: Vec<_> = sessions.iter().filter(|s| within(s.at)).collect();
                    let everyone: HashSet<_> = sessions.iter().map(|s| &s.installation).collect();
                    let all: HashSet<_> = sessions.iter().map(|s| &s.id).collect();
                    entry["totalUsersCount"] = count(everyone.len());
                    entry["totalSessionsCount"] = count(all.len());
                    entry["crashFreeUsersPercentage"] = crash_free(everyone.len(), users.len());
                    entry["crashFreeSessionsPercentage"] = crash_free(all.len(), crashed.len());
                }
                super::without_defaults(entry)
            })
            .collect()
    }
}

fn page_size(query: &[(String, String)]) -> Result<usize, Response> {
    let Some(raw) = one(query, "pageSize") else {
        return Ok(PAGE_DEFAULT);
    };
    match raw.parse::<i32>() {
        Ok(0) => Ok(PAGE_DEFAULT),
        Ok(size) if size > 0 => Ok((size as usize).min(PAGE_MAX)),
        _ => Err(invalid_argument(&format!(
            "Invalid value at 'page_size', \"{raw}\""
        ))),
    }
}

/// Where a page starts, and the token of the page after it. A token is
/// "only valid for the exact same set of filters" and for 10 minutes "after
/// the first request".
pub(super) fn paged<T>(
    all: Vec<T>,
    query: &[(String, String)],
    now: DateTime<Utc>,
) -> Result<(Vec<T>, Option<String>), Response> {
    let size = page_size(query)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    let mut same: Vec<_> = query
        .iter()
        .filter(|(name, _)| name != "pageToken" && name != "pageSize")
        .collect();
    same.sort();
    same.hash(&mut hasher);
    let filters = hasher.finish().to_string();
    let (offset, first) = match one(query, "pageToken").filter(|token| !token.is_empty()) {
        None => (0, now.timestamp()),
        Some(token) => {
            let parts = read_page_token(token).unwrap_or_default();
            let known = match parts.as_slice() {
                [offset, first, of] if *of == filters => {
                    offset.parse::<usize>().ok().zip(first.parse::<i64>().ok())
                }
                _ => None,
            };
            known
                .filter(|(offset, first)| {
                    *offset <= all.len() && now.timestamp() - first <= TOKEN_LIFE_SECS
                })
                .ok_or_else(|| invalid_argument("Invalid page token"))?
        }
    };
    let next = (offset + size < all.len())
        .then(|| page_token(&[(offset + size).to_string(), first.to_string(), filters]));
    Ok((all.into_iter().skip(offset).take(size).collect(), next))
}

/// `reports.get`.
pub(super) fn get(
    inner: &Inner,
    app: &App,
    id: &str,
    query: &[(String, String)],
    now: DateTime<Utc>,
) -> Result<Value, Response> {
    let spec = REPORTS
        .iter()
        .find(|spec| spec.id == id && available(spec, app))
        .ok_or_else(not_found)?;
    // "It is currently only supported for web apps".
    if one(query, "filterExpression").is_some_and(|expression| !expression.is_empty()) {
        return Err(match app.platform {
            Platform::Web => not_modelled("filterExpression"),
            _ => invalid_argument("filter_expression is not supported for this report"),
        });
    }
    match one(query, "metricsMode") {
        None | Some("METRICS_MODE_UNSPECIFIED" | "METRICS_MODE_OBSERVED") => {}
        Some("METRICS_MODE_EXTRAPOLATED") => {
            return Err(invalid_argument(
                "METRICS_MODE_EXTRAPOLATED is only supported for web apps",
            ));
        }
        Some(other) => {
            return Err(invalid_argument(&format!(
                "Invalid value at 'metrics_mode', \"{other}\""
            )));
        }
    }
    let grain = match one(query, "granularity") {
        None | Some("TIME_GRANULARITY_UNSPECIFIED" | "TIME_GRANULARITY_NONE") => Grain::None,
        Some("TIME_GRANULARITY_HOUR") => Grain::Hour,
        Some("TIME_GRANULARITY_DAY") => Grain::Day,
        Some(other) => {
            return Err(invalid_argument(&format!(
                "Invalid value at 'granularity', \"{other}\""
            )));
        }
    };
    let basic_view = match one(query, "view") {
        None | Some("REPORT_VIEW_UNSPECIFIED" | "REPORT_VIEW_FULL") => false,
        Some("REPORT_VIEW_BASIC") => true,
        Some(other) => {
            return Err(invalid_argument(&format!(
                "Invalid value at 'view', \"{other}\""
            )));
        }
    };
    let filters = Filters::read(query, now)?;
    if spec.kind == Kind::TopVariants && filters.issue_id.is_none() {
        return Err(invalid_argument(
            "An issue filter including an issue id is required.",
        ));
    }
    let mut report = basic(spec, app);
    if basic_view {
        return Ok(report);
    }
    let spans = spans(&filters, grain);
    let groups: Vec<Value> = groups(inner, app, spec.kind, &filters)
        .into_iter()
        .map(|group| {
            let mut body = group.of.clone();
            body.insert("metrics".to_string(), Value::Array(group.metrics(&spans)));
            Value::Object(body)
        })
        .collect();
    report["totalSize"] = json!(groups.len());
    let (groups, next) = paged(groups, query, now)?;
    // An empty list is left out, as every default value is.
    if !groups.is_empty() {
        report["groups"] = Value::Array(groups);
    }
    if let Some(next) = next {
        report["nextPageToken"] = json!(next);
    }
    Ok(super::without_defaults(report))
}

fn groups<'a>(inner: &'a Inner, app: &App, kind: Kind, filters: &Filters) -> Vec<Group<'a>> {
    let events: Vec<(&StoredEvent, &StoredIssue)> = inner
        .events
        .iter()
        .filter(|event| event.app == app.app_id)
        .filter_map(|event| Some((event, inner.issue(&app.app_id, &event.issue)?)))
        .filter(|(event, issue)| filters.takes(event, issue))
        .filter(|(_, issue)| kind != Kind::TopIssues || filters.takes_top_issue(issue))
        .collect();
    let sessions: Vec<&StoredSession> = inner
        .sessions
        .iter()
        .filter(|session| session.app == app.app_id && filters.takes_session(session))
        .collect();
    if kind == Kind::AppSummary {
        return vec![Group {
            of: Map::new(),
            events: events.iter().map(|(event, _)| *event).collect(),
            sessions: Some(sessions),
        }];
    }
    let by_version = matches!(kind, Kind::TopVersions | Kind::ReleaseVersions);
    let key = |event: &StoredEvent| match kind {
        Kind::TopIssues => event.issue.clone(),
        Kind::TopVariants => event.variant.clone(),
        Kind::TopOperatingSystems => event.os.display_name(),
        Kind::TopAndroidDevices | Kind::TopAppleDevices => event.device.display_name(),
        _ => event.version.display_name(),
    };
    let mut found: BTreeMap<String, Group<'a>> = BTreeMap::new();
    for (event, issue) in &events {
        let group = found.entry(key(event)).or_insert_with(|| {
            let (name, of) = match kind {
                Kind::TopIssues => (
                    "issue",
                    super::issue_json(inner, app, issue, Some(filters), false),
                ),
                Kind::TopVariants => (
                    "variant",
                    super::variant_json(inner, app, issue, &event.variant),
                ),
                Kind::TopOperatingSystems => ("operatingSystem", event.os.json()),
                Kind::TopAndroidDevices | Kind::TopAppleDevices => ("device", event.device.json()),
                _ => ("version", inner.version_json(&app.app_id, &event.version)),
            };
            Group {
                of: Map::from_iter([(name.to_string(), of)]),
                events: Vec::new(),
                // Issues and variants count "events and distinct impacted
                // users" only.
                sessions: (!matches!(kind, Kind::TopIssues | Kind::TopVariants)).then(Vec::new),
            }
        });
        group.events.push(event);
    }
    for session in sessions {
        let name = match kind {
            Kind::TopOperatingSystems => session.os.display_name(),
            Kind::TopAndroidDevices | Kind::TopAppleDevices => session.device.display_name(),
            Kind::TopIssues | Kind::TopVariants => continue,
            _ => session.version.display_name(),
        };
        // Not documented: a version people use shows without a crash in the
        // version reports, as this project saw, unless the filters name an
        // issue. Systems and devices show only where there are events.
        if by_version && !filters.names_an_issue() && !found.contains_key(&name) {
            let of = inner.version_json(&app.app_id, &session.version);
            found.insert(
                name.clone(),
                Group {
                    of: Map::from_iter([("version".to_string(), of)]),
                    events: Vec::new(),
                    sessions: Some(Vec::new()),
                },
            );
        }
        if let Some(Group {
            sessions: Some(sessions),
            ..
        }) = found.get_mut(&name)
        {
            sessions.push(session);
        }
    }
    let mut groups: Vec<(String, Group<'a>)> = found.into_iter().collect();
    if kind == Kind::ReleaseVersions {
        let released = |group: &Group<'_>| {
            let version = &group.of["version"];
            let text = |name: &str| version[name].as_str().unwrap_or_default().to_string();
            Version::new(&text("displayVersion"), &text("buildVersion"))
        };
        groups.retain(|(_, group)| inner.is_released(&app.app_id, &released(group)));
        // Newest first. Not documented: what "newest" goes by. The stand-in
        // goes by the build number.
        groups.sort_by_cached_key(|(name, group)| {
            let build = released(group).build.parse::<u64>().unwrap_or_default();
            (std::cmp::Reverse(build), std::cmp::Reverse(name.clone()))
        });
        groups.truncate(RELEASE_VERSIONS);
    } else {
        // "Sorted by event count, in descending order."
        groups.sort_by_key(|(_, group)| std::cmp::Reverse(group.events.len()));
    }
    groups.into_iter().map(|(_, group)| group).collect()
}
