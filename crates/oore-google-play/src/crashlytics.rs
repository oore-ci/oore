//! Reads what Crashlytics counts for each version of an app.
//!
//! Google marks this API as alpha: every field is optional here, and counts
//! of users and sessions are approximate. A user is one installation of the
//! app, so an app reinstalled on a device counts again.

use anyhow::{Context, bail};
use serde::Deserialize;
use serde_json::Value;

use crate::{google_error_message, int64};

const BASE: &str = "https://firebasecrashlytics.googleapis.com/v1alpha";
pub const CRASHLYTICS_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";
/// The most groups Crashlytics answers with at once.
const PAGE: &str = "100";

/// A version of the app and how it did over the asked time.
#[derive(Debug, Clone, PartialEq)]
pub struct CrashlyticsVersion {
    /// Version name, such as `2.4.0`.
    pub name: String,
    /// Android version code or iOS build number.
    pub build: String,
    pub users: Option<i64>,
    pub sessions: Option<i64>,
    /// 0..1.
    pub crash_free_users: Option<f64>,
    /// 0..1.
    pub crash_free_sessions: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueSignal {
    /// Newly detected.
    Fresh,
    /// Closed before, and back.
    Regressed,
}

/// A crash or ANR that is new or came back.
#[derive(Debug, Clone, PartialEq)]
pub struct CrashlyticsIssue {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub signal: IssueSignal,
    pub users: Option<i64>,
    pub url: Option<String>,
}

/// One Firebase app, such as `1:1234567890:android:321abc456def7890`.
pub struct Crashlytics<'a> {
    http: &'a reqwest::Client,
    token: &'a str,
    app_id: &'a str,
    base: &'a str,
}

/// The API writes metrics as a list with one entry for the whole time.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Metrics {
    total_users_count: Value,
    total_sessions_count: Value,
    impacted_users_count: Value,
    crash_free_users_percentage: Option<f64>,
    crash_free_sessions_percentage: Option<f64>,
}

fn metrics(group: &Value) -> Metrics {
    serde_json::from_value(group["metrics"][0].clone()).unwrap_or_default()
}

fn groups(report: &Value) -> &[Value] {
    report["groups"].as_array().map_or(&[], Vec::as_slice)
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

impl<'a> Crashlytics<'a> {
    pub fn new(http: &'a reqwest::Client, token: &'a str, app_id: &'a str) -> Self {
        Self {
            http,
            token,
            app_id,
            base: BASE,
        }
    }

    async fn report(&self, name: &str, query: &[(&str, &str)]) -> anyhow::Result<Value> {
        let project = self
            .app_id
            .split(':')
            .nth(1)
            .filter(|number| !number.is_empty())
            .context("the Firebase app ID is not one, such as 1:1234567890:android:321abc")?;
        let response = self
            .http
            .get(format!(
                "{}/projects/{project}/apps/{}/reports/{name}",
                self.base, self.app_id
            ))
            .query(&[("pageSize", PAGE)])
            .query(query)
            .bearer_auth(self.token)
            .send()
            .await
            .context("failed to reach Crashlytics")?;
        let status = response.status();
        let body = response.text().await?;
        if !status.is_success() {
            bail!(
                "Crashlytics refused the {name} report ({status}): {}",
                google_error_message(&body)
            );
        }
        serde_json::from_str(&body)
            .with_context(|| format!("unexpected Crashlytics answer to the {name} report"))
    }

    /// The up to 20 newest versions people use, from `start` up to `end`, both
    /// RFC 3339; Google refuses one without the other. Test builds are left
    /// out: on Android these are the versions on the production track, else the
    /// ones with at least 500 users or 1% of them in the last 2 days.
    /// Crash-free rates of two versions compare only over the same time.
    pub async fn versions(
        &self,
        start: &str,
        end: &str,
    ) -> anyhow::Result<Vec<CrashlyticsVersion>> {
        let report = self
            .report(
                "releaseVersions",
                &[
                    ("filter.interval.startTime", start),
                    ("filter.interval.endTime", end),
                ],
            )
            .await?;
        Ok(parse_versions(&report))
    }

    /// The crashes and ANRs of a version, such as `2.4.0 (141)`, that are new
    /// or came back.
    pub async fn new_issues(&self, version: &str) -> anyhow::Result<Vec<CrashlyticsIssue>> {
        let report = self
            .report(
                "topIssues",
                &[
                    ("filter.version.displayNames", version),
                    ("filter.issue.errorTypes", "FATAL"),
                    ("filter.issue.errorTypes", "ANR"),
                    ("filter.issue.signals", "SIGNAL_FRESH"),
                    ("filter.issue.signals", "SIGNAL_REGRESSED"),
                ],
            )
            .await?;
        Ok(parse_issues(&report))
    }
}

fn parse_versions(report: &Value) -> Vec<CrashlyticsVersion> {
    groups(report)
        .iter()
        .filter_map(|group| {
            let version = &group["version"];
            let of = metrics(group);
            let part = |percentage: f64| percentage / 100.0;
            Some(CrashlyticsVersion {
                name: version["displayVersion"].as_str()?.to_string(),
                build: version["buildVersion"].as_str()?.to_string(),
                users: int64(&of.total_users_count),
                sessions: int64(&of.total_sessions_count),
                crash_free_users: of.crash_free_users_percentage.map(part),
                crash_free_sessions: of.crash_free_sessions_percentage.map(part),
            })
        })
        .collect()
}

fn parse_issues(report: &Value) -> Vec<CrashlyticsIssue> {
    groups(report)
        .iter()
        .filter_map(|group| {
            let issue = &group["issue"];
            let has = |signal: &str| {
                issue["signals"]
                    .as_array()
                    .is_some_and(|all| all.iter().any(|each| each["signal"] == signal))
            };
            let signal = if has("SIGNAL_REGRESSED") {
                IssueSignal::Regressed
            } else if has("SIGNAL_FRESH") {
                IssueSignal::Fresh
            } else {
                return None;
            };
            Some(CrashlyticsIssue {
                id: issue["id"].as_str()?.to_string(),
                title: text(&issue["title"]),
                subtitle: text(&issue["subtitle"]),
                signal,
                users: int64(&metrics(group).impacted_users_count),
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
    async fn answer(status: &str, body: Value) -> (String, tokio::task::JoinHandle<String>) {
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

    fn app<'a>(http: &'a reqwest::Client, base: &'a str) -> Crashlytics<'a> {
        Crashlytics {
            http,
            token: "token",
            app_id: "1:42:android:abc",
            base,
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
                {"version": {"displayVersion": "2.5.0", "buildVersion": "145"}, "metrics": []},
                {"device": {"displayName": "Pixel"}}
            ]}),
        )
        .await;
        let http = reqwest::Client::new();
        let versions = app(&http, &base)
            .versions("2026-12-17T00:00:00Z", "2026-12-24T00:00:00Z")
            .await
            .unwrap();
        assert_eq!(
            versions,
            [
                CrashlyticsVersion {
                    name: "2.4.0".into(),
                    build: "141".into(),
                    users: Some(1780),
                    sessions: Some(5210),
                    crash_free_users: Some(0.995),
                    crash_free_sessions: None,
                },
                CrashlyticsVersion {
                    name: "2.5.0".into(),
                    build: "145".into(),
                    users: None,
                    sessions: None,
                    crash_free_users: None,
                    crash_free_sessions: None,
                },
            ]
        );
        let asked = asked.await.unwrap();
        assert!(
            asked.starts_with("GET /projects/42/apps/1:42:android:abc/reports/releaseVersions?"),
            "{asked}"
        );
    }

    #[tokio::test]
    async fn issues_that_are_neither_new_nor_back_are_left_out() {
        let issue = |id: &str, signals: Value| {
            json!({"issue": {"id": id, "title": "main.dart", "subtitle": "StateError",
                             "signals": signals},
                   "metrics": [{"impactedUsersCount": "9"}]})
        };
        let (base, _) = answer(
            "200 OK",
            json!({"groups": [
                issue("fresh", json!([{"signal": "SIGNAL_FRESH"}])),
                issue("back", json!([{"signal": "SIGNAL_FRESH"}, {"signal": "SIGNAL_REGRESSED"}])),
                issue("early", json!([{"signal": "SIGNAL_EARLY"}])),
            ]}),
        )
        .await;
        let http = reqwest::Client::new();
        let issues = app(&http, &base).new_issues("2.4.0 (141)").await.unwrap();
        let found: Vec<_> = issues
            .iter()
            .map(|issue| (issue.id.as_str(), issue.signal, issue.users))
            .collect();
        assert_eq!(
            found,
            [
                ("fresh", IssueSignal::Fresh, Some(9)),
                ("back", IssueSignal::Regressed, Some(9)),
            ]
        );
    }

    #[tokio::test]
    async fn a_refusal_carries_googles_reason() {
        let (base, _) = answer(
            "403 Forbidden",
            json!({"error": {"message": "Permission denied on resource"}}),
        )
        .await;
        let http = reqwest::Client::new();
        let error = app(&http, &base).new_issues("1 (1)").await.unwrap_err();
        assert!(error.to_string().contains("Permission denied"), "{error}");
    }
}
