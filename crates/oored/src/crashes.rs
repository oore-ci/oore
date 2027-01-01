//! One crash, ANR or caught error of an app, asked from Crashlytics when somebody opens it.
//! Oore keeps none of it: the reports can hold what the app's users did.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use chrono::{DateTime, Days, NaiveDate, Utc};
use oore_contract::{
    CrashEvent, CrashEventSummary, CrashFrame, CrashKey, CrashMoment, CrashReach, CrashReport,
    CrashSession, CrashTrace, CrashlyticsIssue, ListCrashesResponse, ReleaseStore,
};
use oore_google_play::crashlytics::crash::{By, Event, Issue, Of, Reach, Trace, is_id};
use oore_google_play::crashlytics::{
    Crashlytics, CrashlyticsError, CrashlyticsResult, Listed, Span,
};
use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::firebase::account_key;
use crate::project_rbac::ProjectPermission;
use crate::store_connections::require_project;
use crate::store_problem::{explain, explain_crashlytics};
use crate::util::{
    ApiFailure, ApiResult, bad_gateway, bad_request, conflict, not_found, store_error,
};
use crate::version_use::{WEEK_DAYS, kept_issue, last_week};

const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// A Google that cannot be reached is not worth the whole wait that a slow
/// answer gets: someone is looking at the page.
pub(crate) const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Crashlytics keeps reports this long. A day less, as Google counts to the
/// second.
const KEPT_DAYS: u64 = 89;
const MAX_FRAMES: usize = 200;
const MAX_TRACES: usize = 100;
/// The last lines are the ones before the crash.
const MAX_MOMENTS: usize = 500;
/// Frames of each stack in the text a model reads.
const TEXT_FRAMES: usize = 60;

#[derive(Debug, Deserialize)]
pub struct CrashQuery {
    pub store: ReleaseStore,
    /// Name and build, such as `2.4.0 (141)`.
    pub version: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ListCrashesQuery {
    pub store: ReleaseStore,
    /// Name and build, such as `2.4.0 (141)`.
    pub version: Option<String>,
    /// The errors the app caught, in place of crashes and ANRs.
    #[serde(default)]
    pub non_fatal: bool,
}

/// One client for every crash page, so that a page reuses the connections
/// to Google that the page before it opened.
fn client() -> reqwest::Client {
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(READ_TIMEOUT)
            .build()
            .unwrap_or_default()
    });
    CLIENT.clone()
}

/// The Firebase app of a store, ready to be asked.
pub(crate) struct Source {
    http: reqwest::Client,
    token: zeroize::Zeroizing<String>,
    /// The key the token was made with, to drop the token if Google refuses it.
    key: zeroize::Zeroizing<String>,
    /// The token was made for an earlier request.
    reused: bool,
    /// Google answered 401 to the token.
    turned_down: std::sync::atomic::AtomicBool,
    account: Option<String>,
    pub(crate) app_id: String,
}

/// The Firebase app that is connected for a store.
pub(crate) async fn connected_app(
    state: &AppState,
    project_id: &str,
    store: ReleaseStore,
) -> Result<(String, String), ApiFailure> {
    sqlx::query_as(
        "SELECT a.app_id, f.service_account_secret FROM firebase_apps a \
         JOIN project_firebase f ON f.project_id = a.project_id \
         WHERE a.project_id = ?1 AND a.platform = ?2",
    )
    .bind(project_id)
    .bind(store.platform())
    .fetch_optional(&state.db)
    .await
    .map_err(|e| store_error("Failed to load the Firebase connection", e))?
    .ok_or_else(|| {
        conflict(
            "firebase_not_connected",
            "This app is not connected to Firebase on this store",
        )
    })
}

fn unavailable(problem: oore_contract::StoreProblem) -> ApiFailure {
    warn!(detail = ?problem.detail, "Crashlytics could not be asked for a crash");
    bad_gateway("crashlytics_unavailable", problem.message)
}

impl Source {
    /// Asks the store's Firebase app. When Google turns down a token that an
    /// earlier request left, asks once more with a new one, so a token that
    /// ran out early costs a moment and not an error page.
    pub(crate) async fn ask<T, F>(
        state: &AppState,
        project_id: &str,
        store: ReleaseStore,
        ask: impl Fn(Arc<Self>) -> F,
    ) -> Result<T, ApiFailure>
    where
        F: Future<Output = Result<T, ApiFailure>>,
    {
        let source = Arc::new(Self::open(state, project_id, store).await?);
        let answer = ask(source.clone()).await;
        if !source
            .turned_down
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            return answer;
        }
        // Whatever made it, a refused token must not meet the next request.
        crate::google_tokens::forget(
            &source.key,
            oore_google_play::crashlytics::CRASHLYTICS_SCOPE,
            &source.token,
        )
        .await;
        if !source.reused {
            return answer;
        }
        let fresh = Arc::new(Self::open(state, project_id, store).await?);
        let answer = ask(fresh.clone()).await;
        if fresh.turned_down.load(std::sync::atomic::Ordering::Relaxed) {
            crate::google_tokens::forget(
                &fresh.key,
                oore_google_play::crashlytics::CRASHLYTICS_SCOPE,
                &fresh.token,
            )
            .await;
        }
        answer
    }

    async fn open(
        state: &AppState,
        project_id: &str,
        store: ReleaseStore,
    ) -> Result<Self, ApiFailure> {
        let (app_id, secret) = connected_app(state, project_id, store).await?;
        let http = client();
        let key = account_key(state, project_id, &secret)
            .await
            .map_err(|error| unavailable(explain("Firebase", None, &error)))?;
        let account = oore_google_play::service_account_email(&key).ok();
        // A page of a crash is several requests in a row; each used to sign
        // and trade a new token first.
        match crate::google_tokens::kept(
            &http,
            &key,
            oore_google_play::crashlytics::CRASHLYTICS_SCOPE,
        )
        .await
        {
            Ok((token, reused)) => Ok(Self {
                http,
                token,
                key,
                reused,
                turned_down: std::sync::atomic::AtomicBool::new(false),
                account,
                app_id,
            }),
            Err(error) => Err(unavailable(explain("Firebase", account, &error))),
        }
    }

    fn crashlytics(&self) -> Crashlytics<'_> {
        Crashlytics::new(&self.http, &self.token, &self.app_id)
    }

    fn refused(&self, error: &CrashlyticsError) -> ApiFailure {
        if matches!(error, CrashlyticsError::SignInRefused(_)) {
            self.turned_down
                .store(true, std::sync::atomic::Ordering::Relaxed);
        }
        unavailable(explain_crashlytics(
            &self.app_id,
            self.account.clone(),
            error,
        ))
    }

    /// The crash as a page shows it. What Crashlytics leaves out of it, say
    /// the count by device, is empty.
    pub(crate) async fn crash(
        &self,
        crash_id: &str,
        version: Option<&str>,
    ) -> Result<CrashReport, ApiFailure> {
        let api = self.crashlytics();
        let now = Utc::now();
        let week = last_week(now);
        let of = Of {
            issue: crash_id,
            version,
        };
        let every = Of {
            version: None,
            ..of
        };
        let kept = Span {
            start: now - Days::new(KEPT_DAYS),
            end: now,
        };
        // A stack trace matters more than a count, so each fails alone.
        let newest = async {
            let events = told("the reports", api.events(kept, of).await);
            let whole = match events.first() {
                Some(event) => told("the newest report", api.event(event.id()).await),
                None => None,
            };
            (events, whole)
        };
        let (issue, reach, versions, devices, systems, (events, whole)) = tokio::join!(
            api.issue(crash_id),
            api.issue_days(week, of),
            api.issue_by(week, every, By::Version),
            api.issue_by(week, of, By::Device),
            api.issue_by(week, of, By::System),
            newest,
        );
        let issue = issue.map_err(|error| match error {
            // The app answered before, so it is the crash that is not there.
            CrashlyticsError::NoSuchApp => {
                not_found("crash_not_found", "Crashlytics has no such crash")
            }
            error => self.refused(&error),
        })?;
        let (reach, days) = told("its days", reach);
        Ok(CrashReport {
            state: issue.state.to_lowercase(),
            signals: signals(&issue),
            first_seen_at: seconds(issue.first_seen_time),
            issue: shown_issue(issue, crash_id, &reach),
            days: week_days(now.date_naive(), &days),
            versions: shown_reach(told("its versions", versions)),
            devices: shown_reach(told("its devices", devices)),
            systems: shown_reach(told("its systems", systems)),
            stack_trace: whole.as_ref().and_then(stack_text),
            events: events.iter().map(summary).collect(),
        })
    }
}

/// What was read, or nothing with a line in the log.
fn told<T: Default>(what: &str, read: CrashlyticsResult<T>) -> T {
    read.unwrap_or_else(|error| {
        warn!(%error, "Crashlytics did not say {what} of a crash");
        T::default()
    })
}

fn seconds(at: Option<DateTime<Utc>>) -> Option<i64> {
    at.map(|at| at.timestamp())
}

fn signals(issue: &Issue) -> Vec<String> {
    issue
        .signals
        .iter()
        .filter_map(|each| Some(each.signal.strip_prefix("SIGNAL_")?.to_lowercase()))
        .filter(|name| name != "unspecified")
        .collect()
}

fn shown_issue(issue: Issue, crash_id: &str, reach: &Reach) -> CrashlyticsIssue {
    CrashlyticsIssue {
        id: crash_id.to_string(),
        kind: issue.kind().as_str().to_string(),
        title: issue.title,
        subtitle: issue.subtitle,
        devices: reach.devices,
        events: reach.events,
        first_version: issue.first_seen_version,
        last_version: issue.last_seen_version,
        last_seen_at: seconds(issue.last_seen_time),
        url: issue.uri,
    }
}

/// Every day of the week, with nothing on the ones Crashlytics left out.
fn week_days(today: NaiveDate, days: &BTreeMap<NaiveDate, Reach>) -> Vec<CrashReach> {
    if days.is_empty() {
        return Vec::new();
    }
    (0..WEEK_DAYS)
        .rev()
        .map(|ago| {
            let day = today - Days::new(ago);
            let reach = days.get(&day).cloned().unwrap_or(Reach {
                events: Some(0),
                devices: Some(0),
            });
            CrashReach {
                name: day.to_string(),
                events: reach.events,
                devices: reach.devices,
            }
        })
        .collect()
}

fn shown_reach(found: Vec<(String, Reach)>) -> Vec<CrashReach> {
    found
        .into_iter()
        .map(|(name, reach)| CrashReach {
            name,
            events: reach.events,
            devices: reach.devices,
        })
        .collect()
}

fn summary(event: &Event) -> CrashEventSummary {
    let version = &event.version;
    CrashEventSummary {
        id: event.id().to_string(),
        at: seconds(event.event_time),
        version: format!("{} ({})", version.display_version, version.build_version),
        device: event.device.shown(),
        system: event.operating_system.display_name.clone(),
    }
}

fn some(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}

fn first_of<const N: usize>(texts: [&str; N]) -> String {
    texts
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn shown_trace(trace: &Trace, kind: &str) -> CrashTrace {
    let title = if kind == "thread" {
        first_of([&trace.name, &trace.title, "Thread"])
    } else {
        first_of([&trace.r#type, &trace.title, "Exception"])
    };
    let message = first_of([&trace.exception_message, &trace.subtitle, &trace.signal]);
    CrashTrace {
        title,
        message,
        kind: kind.to_string(),
        caused_previous: false,
        blamed: trace.blamed || trace.crashed,
        frames: trace
            .frames
            .iter()
            .take(MAX_FRAMES)
            .map(|frame| CrashFrame {
                symbol: frame.symbol.clone(),
                file: some(&frame.file),
                line: frame.line.0.filter(|line| *line > 0),
                library: some(&frame.library),
                own: frame.owner == "DEVELOPER",
                blamed: frame.blamed,
            })
            .collect(),
    }
}

/// The exceptions, then the threads with the crashed one first. Android
/// repeats the exception's stack as its thread; it is said once.
fn traces(event: &Event) -> Vec<CrashTrace> {
    let mut all: Vec<CrashTrace> = Vec::new();
    for (at, exception) in event.exceptions.iter().chain(&event.errors).enumerate() {
        all.push(CrashTrace {
            caused_previous: at > 0 && exception.nested,
            ..shown_trace(exception, "exception")
        });
    }
    let mut threads: Vec<&Trace> = event
        .threads
        .iter()
        .filter(|thread| {
            !thread.frames.is_empty()
                && !event
                    .exceptions
                    .iter()
                    .any(|exception| exception.frames == thread.frames)
        })
        .collect();
    threads.sort_by_key(|thread| !(thread.crashed || thread.blamed));
    all.extend(
        threads
            .into_iter()
            .map(|thread| shown_trace(thread, "thread")),
    );
    all.truncate(MAX_TRACES);
    all
}

/// The part of an event a model may read: what broke and where, as text.
fn stack_text(event: &Event) -> Option<String> {
    let all = traces(event);
    let blamed = all
        .iter()
        .filter(|trace| trace.kind == "exception" || trace.blamed);
    let mut lines = Vec::new();
    for trace in blamed {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        let mut head = if trace.caused_previous {
            "Caused by: ".to_string()
        } else {
            String::new()
        };
        if trace.kind == "thread" {
            head.push_str("Thread ");
        }
        head.push_str(&trace.title);
        if !trace.message.is_empty() {
            head.push_str(": ");
            head.push_str(&without_personal(&trace.message));
        }
        lines.push(head);
        lines.extend(trace.frames.iter().take(TEXT_FRAMES).map(frame_line));
        if trace.frames.len() > TEXT_FRAMES {
            lines.push(format!("    … {} more", trace.frames.len() - TEXT_FRAMES));
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn frame_line(frame: &CrashFrame) -> String {
    let mut line = format!("    at {}", frame.symbol);
    match (&frame.file, frame.line) {
        (Some(file), Some(at)) => line.push_str(&format!(" ({file}:{at})")),
        (Some(file), None) => line.push_str(&format!(" ({file})")),
        (None, _) => {
            if let Some(library) = &frame.library {
                line.push_str(&format!(" ({library})"));
            }
        }
    }
    line
}

/// Digits that are no more than this are a count, a code or a year.
const SHORT_NUMBER: usize = 6;
const LONG_TOKEN: usize = 20;

/// An error's own words without what may name a person: email addresses, what
/// a link asks for, long numbers (phones, accounts, places) and tokens. It
/// cannot know a name in plain words.
pub(crate) fn without_personal(text: &str) -> String {
    let edge = |c: char| c.is_whitespace() || "\"'`<>()[]{},;=|".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let mut end = rest.find(edge).unwrap_or(rest.len());
        if rest[..end].contains("://") {
            // A link has `=`, `,` and `;` of its own.
            let link_end = |c: char| edge(c) && !"=,;|".contains(c);
            end = rest.find(link_end).unwrap_or(rest.len());
        }
        let (word, after) = rest.split_at(end);
        out.push_str(&clean_word(word));
        let next = after.chars().next().map_or(0, char::len_utf8);
        out.push_str(&after[..next]);
        rest = &after[next..];
    }
    without_long_numbers(&out)
}

fn clean_word(word: &str) -> String {
    if let Some(at) = word.find("://") {
        let path = at + 3;
        let end = word[path..]
            .find(['?', '#'])
            .map_or(word.len(), |i| path + i);
        // Each part of the path may be a token of its own.
        let kept: Vec<String> = word[path..end].split('/').map(clean_word).collect();
        let cut = if end < word.len() { "?…" } else { "" };
        return format!("{}{}{cut}", &word[..path], kept.join("/"));
    }
    // `Object@1f2e3d` is no address: nothing after its @ has a dot.
    if let Some((name, host)) = word.split_once('@')
        && !name.is_empty()
        && host.contains('.')
    {
        return "<email>".to_string();
    }
    let bare = word.trim_end_matches(['.', ':', '!', '?']);
    let digits = bare.bytes().filter(u8::is_ascii_digit).count();
    let opaque = bare.len() >= LONG_TOKEN
        && digits >= 4
        && bare
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.+/".contains(&b))
        && bare.bytes().any(|b| b.is_ascii_alphabetic())
        && !bare.contains("0x");
    if opaque {
        return format!("<token>{}", &word[bare.len()..]);
    }
    word.to_string()
}

/// A run of digits, also with a space, dot or dash between them.
fn without_long_numbers(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < chars.len() {
        let inside_word = at > 0 && (chars[at - 1].is_alphanumeric() || chars[at - 1] == '_');
        if !chars[at].is_ascii_digit() || inside_word {
            out.push(chars[at]);
            at += 1;
            continue;
        }
        let mut end = at;
        let mut digits = 0;
        while end < chars.len() {
            if chars[end].is_ascii_digit() {
                digits += 1;
                end += 1;
            } else if matches!(chars[end], ' ' | '.' | '-')
                && chars.get(end + 1).is_some_and(char::is_ascii_digit)
            {
                end += 1;
            } else {
                break;
            }
        }
        // `0x7f…` and `12ab` go on as a word: an address or a name.
        let word_goes_on = chars.get(end).is_some_and(|c| c.is_alphabetic());
        if digits > SHORT_NUMBER && !word_goes_on {
            out.push_str("<number>");
        } else {
            out.extend(&chars[at..end]);
        }
        at = end;
    }
    out
}

fn value_text(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_string)
}

/// The last ones, oldest first, whichever way Google sent them.
fn moments(mut all: Vec<CrashMoment>) -> Vec<CrashMoment> {
    all.sort_by_key(|moment| moment.at);
    let from = all.len().saturating_sub(MAX_MOMENTS);
    all.split_off(from)
}

fn session(event: &Event) -> CrashSession {
    CrashSession {
        user_id: some(&event.user.id),
        keys: event
            .custom_keys
            .iter()
            .map(|(name, value)| CrashKey {
                name: name.clone(),
                value: value_text(value),
            })
            .collect(),
        logs: moments(
            event
                .logs
                .iter()
                .map(|line| CrashMoment {
                    at: seconds(line.log_time),
                    text: line.message.clone(),
                })
                .collect(),
        ),
        breadcrumbs: moments(
            event
                .breadcrumbs
                .iter()
                .map(|crumb| {
                    let params: Vec<String> = crumb
                        .params
                        .iter()
                        .map(|(name, value)| format!("{name}={}", value_text(value)))
                        .collect();
                    CrashMoment {
                        at: seconds(crumb.event_time),
                        text: [crumb.title.clone(), params.join(" ")]
                            .join(" ")
                            .trim_end()
                            .to_string(),
                    }
                })
                .collect(),
        ),
    }
}

fn shown_event(event: &Event, with_session: bool) -> CrashEvent {
    CrashEvent {
        event: summary(event),
        traces: traces(event),
        architecture: some(&event.device.architecture),
        process_state: some(&event.process_state.to_lowercase()),
        orientation: some(&event.device_orientation.to_lowercase()),
        modified_system: {
            let state = event.operating_system.modification_state.to_uppercase();
            state.contains("MODIFIED") && !state.contains("UNMODIFIED")
        },
        memory_free: event.memory.free.0,
        memory_used: event.memory.used.0,
        storage_free: event.storage.free.0,
        storage_used: event.storage.used.0,
        session: with_session.then(|| session(event)),
    }
}

/// A crash ID goes into an address at Google's.
pub(crate) fn check_crash_id(crash_id: &str) -> Result<(), ApiFailure> {
    if is_id(crash_id) {
        Ok(())
    } else {
        Err(not_found(
            "crash_not_found",
            "Crashlytics has no such crash",
        ))
    }
}

/// `GET /v1/projects/{project_id}/crashes`
pub async fn list_crashes(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Query(query): Query<ListCrashesQuery>,
) -> ApiResult<ListCrashesResponse> {
    require_project(&state, &auth, &project_id, ProjectPermission::Read).await?;
    let Some(version) = query.version.as_deref().filter(|text| !text.is_empty()) else {
        return Err(bad_request(
            "invalid_input",
            "Send version, such as 2.4.0 (141)",
        ));
    };
    let week = last_week(Utc::now());
    let listed = if query.non_fatal {
        Listed::NonFatals
    } else {
        Listed::CrashesAndAnrs
    };
    let mut found = Source::ask(&state, &project_id, query.store, |source| async move {
        source
            .crashlytics()
            .issues(week, version, listed, false)
            .await
            .map_err(|error| source.refused(&error))
    })
    .await?;
    found.sort_by_key(|issue| Reverse((issue.users, issue.events)));
    Ok(Json(ListCrashesResponse {
        crashes: found.into_iter().map(kept_issue).collect(),
    }))
}

/// `GET /v1/projects/{project_id}/crashes/{crash_id}`
pub async fn get_crash(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((project_id, crash_id)): Path<(String, String)>,
    Query(query): Query<CrashQuery>,
) -> ApiResult<CrashReport> {
    require_project(&state, &auth, &project_id, ProjectPermission::Read).await?;
    check_crash_id(&crash_id)?;
    let version = query.version.as_deref().filter(|text| !text.is_empty());
    let crash_id = crash_id.as_str();
    Source::ask(&state, &project_id, query.store, |source| async move {
        source.crash(crash_id, version).await
    })
    .await
    .map(Json)
}

/// `GET /v1/projects/{project_id}/crashes/{crash_id}/events/{event_id}`
pub async fn get_crash_event(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path((project_id, crash_id, event_id)): Path<(String, String, String)>,
    Query(query): Query<CrashQuery>,
) -> ApiResult<CrashEvent> {
    require_project(&state, &auth, &project_id, ProjectPermission::Read).await?;
    check_crash_id(&crash_id)?;
    // Testers and other viewers do not see what the app's users did.
    let with_session = require_project(&state, &auth, &project_id, ProjectPermission::TriggerBuild)
        .await
        .is_ok();
    let event_id = event_id.as_str();
    let event = Source::ask(&state, &project_id, query.store, |source| async move {
        source
            .crashlytics()
            .event(event_id)
            .await
            .map_err(|error| source.refused(&error))
    })
    .await?
    .ok_or_else(|| {
        not_found(
            "crash_not_found",
            "Google no longer keeps this report of the crash",
        )
    })?;
    Ok(Json(shown_event(&event, with_session)))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn event() -> Event {
        serde_json::from_value(json!({
            "name": "projects/1/apps/2/events/E1",
            "eventTime": "2026-12-28T10:00:00Z",
            "version": {"displayVersion": "2.4.0", "buildVersion": "141"},
            "device": {"companyName": "Samsung", "marketingName": "Galaxy S23"},
            "operatingSystem": {"displayName": "Android (14)", "modificationState": "UNMODIFIED"},
            "user": {"id": "customer-77"},
            "customKeys": {"screen": "checkout", "items": 3},
            "logs": [{"logTime": "2026-12-28T09:59:59Z", "message": "pay sam@example.com"},
                     {"logTime": "2026-12-28T09:59:50Z", "message": "open cart"}],
            "breadcrumbs": [{"title": "screen_view", "params": {"name": "Checkout"}}],
            "exceptions": [
                {"type": "FlutterError", "exceptionMessage": "No card for sam@example.com",
                 "frames": [{"symbol": "Cart.pay", "file": "cart.dart", "line": "88",
                             "owner": "DEVELOPER", "blamed": true}]},
                {"type": "StateError", "nested": true, "frames": [{"symbol": "Card.of"}]}
            ],
            "threads": [
                {"name": "worker", "frames": [{"symbol": "epoll", "library": "libc.so"}]},
                {"name": "main", "crashed": true, "frames": [{"symbol": "Cart.pay",
                 "file": "cart.dart", "line": "88", "owner": "DEVELOPER", "blamed": true}]},
                {"name": "raster", "blamed": true, "frames": [{"symbol": "draw"}]}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn a_crash_is_told_once_and_the_fault_before_the_rest() {
        let all = traces(&event());
        let titles: Vec<_> = all.iter().map(|trace| trace.title.as_str()).collect();
        assert_eq!(titles, ["FlutterError", "StateError", "raster", "worker"]);
        assert!(all[1].caused_previous);
        assert!(all[0].frames[0].own && all[0].frames[0].blamed);
    }

    #[test]
    fn the_text_for_a_model_holds_nothing_of_the_session() {
        let text = stack_text(&event()).unwrap();
        assert_eq!(
            text,
            "FlutterError: No card for <email>\n    at Cart.pay (cart.dart:88)\n\n\
             Caused by: StateError\n    at Card.of\n\n\
             Thread raster\n    at draw"
        );
        assert_eq!(stack_text(&Event::default()), None);
    }

    #[test]
    fn a_session_is_only_for_who_may_see_it() {
        assert!(shown_event(&event(), false).session.is_none());
        let shown = shown_event(&event(), true);
        assert!(!shown.modified_system);
        let session = shown.session.unwrap();
        assert_eq!(session.user_id.as_deref(), Some("customer-77"));
        assert_eq!(session.logs[0].text, "open cart");
        assert_eq!(session.breadcrumbs[0].text, "screen_view name=Checkout");
        assert_eq!(session.keys[0].value, "3");
    }

    #[test]
    fn personal_parts_of_a_message_go_and_the_error_stays() {
        for (said, kept) in [
            (
                "RangeError (index): Invalid value: Not in 0..4: 12",
                "RangeError (index): Invalid value: Not in 0..4: 12",
            ),
            ("user=sam.k@example.co.in failed", "user=<email> failed"),
            ("call +91 98765 43210 now", "call +<number> now"),
            ("at 12.971598,77.594566", "at <number>,<number>"),
            (
                "GET https://api.example.com/v1/users/12345678?token=abc#x 500",
                "GET https://api.example.com/v1/users/<number>?… 500",
            ),
            (
                "Bad key 'made_up_token_1a2b3c4d5e6f7g8h'.",
                "Bad key '<token>'.",
            ),
            ("id 123e4567-e89b-12d3-a456-426614174000", "id <token>"),
            (
                "Attempt to invoke 'int java.lang.String.length()' on Foo@1f2e3d4",
                "Attempt to invoke 'int java.lang.String.length()' on Foo@1f2e3d4",
            ),
            (
                "SIGSEGV 0x00000000000000a8 code 11, year 2026",
                "SIGSEGV 0x00000000000000a8 code 11, year 2026",
            ),
            ("नाम: 1234 é", "नाम: 1234 é"),
        ] {
            assert_eq!(without_personal(said), kept, "{said}");
        }
    }

    #[test]
    fn a_week_has_every_day_or_none() {
        let today: NaiveDate = "2026-12-28".parse().unwrap();
        assert!(week_days(today, &BTreeMap::new()).is_empty());
        let reach = Reach {
            events: Some(4),
            devices: Some(2),
        };
        let days = week_days(today, &BTreeMap::from([(today, reach)]));
        assert_eq!(days.len(), 7);
        assert_eq!(
            (days[0].name.as_str(), days[0].events),
            ("2026-12-22", Some(0))
        );
        assert_eq!(days[6].events, Some(4));
    }
}
