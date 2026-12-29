//! One crash or ANR: what Crashlytics says about it, where it happens, and
//! the reports phones sent, with their stack traces.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use super::{BY_DAY, Crashlytics, CrashlyticsError, CrashlyticsResult, Span, groups, metrics};
use crate::int64;

/// What a list of reports needs of each. A whole one has every thread.
const LISTED: &str = "eventId,name,eventTime,version,device,operatingSystem";
/// The most reports asked for at once.
const LISTED_PAGE: &str = "50";
/// The most groups of a breakdown.
const GROUPS: usize = 10;

/// Google leaves fields out or sends null.
fn or_default<'de, D: Deserializer<'de>, T: Default + Deserialize<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Google sends whole numbers as text.
fn number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    Ok(int64(&Value::deserialize(deserializer)?))
}

macro_rules! answered {
    ($($(#[$doc:meta])* $name:ident { $($(#[$field_doc:meta])* $field:ident: $type:ty),* $(,)? })*) => {$(
        $(#[$doc])*
        #[derive(Debug, Clone, Default, PartialEq, Deserialize)]
        #[serde(rename_all = "camelCase", default)]
        pub struct $name {
            $($(#[$field_doc])* #[serde(deserialize_with = "or_default")] pub $field: $type,)*
        }
    )*};
}

/// A whole number, sent as text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Count(pub Option<i64>);

impl<'de> Deserialize<'de> for Count {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        number(deserializer).map(Self)
    }
}

answered! {
    /// A crash or ANR as Crashlytics groups it.
    Issue {
        id: String,
        title: String,
        subtitle: String,
        /// `FATAL`, `NON_FATAL` or `ANR`.
        error_type: String,
        /// `OPEN`, `CLOSED` or `MUTED`.
        state: String,
        signals: Vec<Signal>,
        first_seen_version: Option<String>,
        last_seen_version: Option<String>,
        first_seen_time: Option<DateTime<Utc>>,
        last_seen_time: Option<DateTime<Utc>>,
        uri: Option<String>,
    }
    Signal {
        /// Such as `SIGNAL_REGRESSED`.
        signal: String,
    }
    /// One report from one phone.
    Event {
        event_id: String,
        name: String,
        event_time: Option<DateTime<Utc>>,
        version: Version,
        device: Device,
        operating_system: System,
        memory: Space,
        storage: Space,
        device_orientation: String,
        process_state: String,
        /// Android only, the last one thrown first.
        exceptions: Vec<Trace>,
        /// Apple only.
        errors: Vec<Trace>,
        threads: Vec<Trace>,
        user: User,
        custom_keys: BTreeMap<String, Value>,
        logs: Vec<LogLine>,
        breadcrumbs: Vec<Breadcrumb>,
    }
    Version { display_version: String, build_version: String }
    Device {
        display_name: String,
        marketing_name: String,
        company_name: String,
        manufacturer: String,
        model: String,
        architecture: String,
    }
    System { display_name: String, modification_state: String }
    /// Bytes.
    Space { used: Count, free: Count }
    User { id: String }
    LogLine { log_time: Option<DateTime<Utc>>, message: String }
    Breadcrumb {
        event_time: Option<DateTime<Utc>>,
        title: String,
        params: BTreeMap<String, Value>,
    }
    /// The stack of an exception, an error or a thread.
    Trace {
        /// The exception's class.
        r#type: String,
        exception_message: String,
        title: String,
        subtitle: String,
        /// The thread's name.
        name: String,
        /// The signal a native thread was stopped by.
        signal: String,
        /// Another exception was thrown because of this one.
        nested: bool,
        crashed: bool,
        /// Crashlytics thinks the fault is here.
        blamed: bool,
        frames: Vec<Frame>,
    }
    Frame {
        symbol: String,
        file: String,
        line: Count,
        library: String,
        /// `DEVELOPER`, `VENDOR`, `RUNTIME`, `PLATFORM` or `SYSTEM`.
        owner: String,
        blamed: bool,
    }
}

impl Event {
    /// Its ID, also where Google sends only the full name.
    pub fn id(&self) -> &str {
        if self.event_id.is_empty() {
            self.name.rsplit('/').next().unwrap_or_default()
        } else {
            &self.event_id
        }
    }
}

/// What a crash is counted by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    Version,
    Device,
    System,
}

/// How often a crash happened, and on how many devices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reach {
    pub events: Option<i64>,
    pub devices: Option<i64>,
}

/// Which reports of an issue to look at.
#[derive(Debug, Clone, Copy)]
pub struct Of<'a> {
    pub issue: &'a str,
    /// Only one version, such as `2.4.0 (141)`.
    pub version: Option<&'a str>,
}

impl<'a> Of<'a> {
    fn query(self) -> Vec<(&'a str, &'a str)> {
        let mut query = vec![("filter.issue.id", self.issue)];
        if let Some(version) = self.version {
            query.push(("filter.version.displayNames", version));
        }
        query
    }
}

fn read<T: serde::de::DeserializeOwned>(value: Value) -> CrashlyticsResult<T> {
    serde_json::from_value(value)
        .map_err(|error| CrashlyticsError::Refused(format!("unexpected answer: {error}")))
}

fn read_events(mut answer: Value) -> CrashlyticsResult<Vec<Event>> {
    match answer["events"].take() {
        Value::Null => Ok(Vec::new()),
        events => read(events),
    }
}

/// An ID that is safe in an address.
pub fn is_id(text: &str) -> bool {
    (1..=128).contains(&text.len())
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

impl Crashlytics<'_> {
    pub async fn issue(&self, id: &str) -> CrashlyticsResult<Issue> {
        if !is_id(id) {
            return Err(CrashlyticsError::NoSuchApp);
        }
        read(self.get(&format!("issues/{id}"), &[]).await?)
    }

    /// The newest reports of an issue, without their stack traces.
    pub async fn events(&self, span: Span, of: Of<'_>) -> CrashlyticsResult<Vec<Event>> {
        let mut query = of.query();
        query.extend([("pageSize", LISTED_PAGE), ("readMask", LISTED)]);
        read_events(self.get_over("events", span, &query).await?)
    }

    /// One whole report. `None` once Google no longer keeps it.
    pub async fn event(&self, id: &str) -> CrashlyticsResult<Option<Event>> {
        if !is_id(id) {
            return Ok(None);
        }
        let name = format!("{}/events/{id}", self.resource()?);
        let answer = self.get("events:batchGet", &[("names", &name)]).await?;
        Ok(read_events(answer)?.into_iter().next())
    }

    /// The whole time first, then each day in UTC.
    pub async fn issue_days(
        &self,
        span: Span,
        of: Of<'_>,
    ) -> CrashlyticsResult<(Reach, BTreeMap<NaiveDate, Reach>)> {
        let mut query = of.query();
        query.push(BY_DAY);
        let report = self.report("appSummary", span, &query).await?;
        let mut whole = Reach::default();
        let mut days = BTreeMap::new();
        for of in groups(&report).iter().take(1).flat_map(metrics) {
            let reach = Reach {
                events: int64(&of.events_count),
                devices: int64(&of.impacted_users_count),
            };
            match of.day() {
                Some(day) => {
                    days.insert(day, reach);
                }
                None => whole = reach,
            }
        }
        Ok((whole, days))
    }

    /// Where an issue happens, most reports first.
    pub async fn issue_by(
        &self,
        span: Span,
        of: Of<'_>,
        by: By,
    ) -> CrashlyticsResult<Vec<(String, Reach)>> {
        let name = match (by, self.is_apple()) {
            (By::Version, _) => "topVersions",
            (By::System, _) => "topOperatingSystems",
            (By::Device, true) => "topAppleDevices",
            (By::Device, false) => "topAndroidDevices",
        };
        let report = self.report(name, span, &of.query()).await?;
        let mut found: Vec<_> = groups(&report)
            .iter()
            .filter_map(|group| {
                let name = match by {
                    By::Version => group["version"]["displayName"].as_str()?.to_string(),
                    By::System => group["operatingSystem"]["displayName"]
                        .as_str()?
                        .to_string(),
                    By::Device => read::<Device>(group["device"].clone()).ok()?.shown(),
                };
                let of = metrics(group).into_iter().next()?;
                let events = int64(&of.events_count).filter(|count| *count > 0)?;
                Some((
                    name,
                    Reach {
                        events: Some(events),
                        devices: int64(&of.impacted_users_count),
                    },
                ))
            })
            .collect();
        found.sort_by_key(|(_, reach)| std::cmp::Reverse(reach.events));
        found.truncate(GROUPS);
        Ok(found)
    }
}

impl Device {
    /// "Google Pixel 6", or the maker's own number where nobody knows better.
    pub fn shown(&self) -> String {
        let of = |known: &str, raw: &str| if known.is_empty() { raw } else { known }.to_string();
        let maker = of(&self.company_name, &self.manufacturer);
        let model = of(&self.marketing_name, &self.model);
        if model.is_empty() {
            of(&self.display_name, &maker)
        } else if maker.is_empty() || model.to_lowercase().starts_with(&maker.to_lowercase()) {
            model
        } else {
            format!("{maker} {model}")
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::tests::{answer, app, span};
    use super::*;

    const OF: Of<'static> = Of {
        issue: "abc",
        version: Some("2.4.0 (141)"),
    };

    #[tokio::test]
    async fn a_report_carries_its_traces_and_survives_missing_fields() {
        let (base, asked) = answer(
            "200 OK",
            json!({"events": [{
                "name": "projects/42/apps/1:42:android:abc/events/E1_2",
                "version": {"displayVersion": "2.4.0", "buildVersion": "141"},
                "device": {"companyName": "Google", "marketingName": "Pixel 8"},
                "memory": {"free": "1024"},
                "user": null,
                "customKeys": {"screen": "checkout"},
                "exceptions": [{
                    "type": "io.flutter.FlutterError",
                    "exceptionMessage": "Null check",
                    "blamed": true,
                    "frames": [{"symbol": "Cart.pay", "file": "cart.dart", "line": "88",
                                "owner": "DEVELOPER", "blamed": true}, {"symbol": null}]
                }]
            }]}),
        )
        .await;
        let http = reqwest::Client::new();
        let event = app(&http, &base).event("E1_2").await.unwrap().unwrap();
        assert_eq!(event.id(), "E1_2");
        assert_eq!(event.device.shown(), "Google Pixel 8");
        assert_eq!(event.memory.free, Count(Some(1024)));
        assert_eq!(event.exceptions[0].frames[0].line, Count(Some(88)));
        assert!(asked.await.unwrap().starts_with(
            "GET /projects/42/apps/1:42:android:abc/events:batchGet?names=projects%2F42%2F"
        ));
    }

    #[tokio::test]
    async fn reach_has_a_whole_and_its_days() {
        let (base, asked) = answer(
            "200 OK",
            json!({"groups": [{"metrics": [
                {"startTime": "2026-12-22T00:00:00Z", "endTime": "2026-12-24T11:00:00Z",
                 "eventsCount": "9", "impactedUsersCount": "4"},
                {"startTime": "2026-12-23T00:00:00Z", "endTime": "2026-12-24T00:00:00Z",
                 "eventsCount": "7", "impactedUsersCount": "3"},
            ]}]}),
        )
        .await;
        let http = reqwest::Client::new();
        let (whole, days) = app(&http, &base).issue_days(span(), OF).await.unwrap();
        assert_eq!((whole.events, whole.devices), (Some(9), Some(4)));
        assert_eq!(days.len(), 1);
        let asked = asked.await.unwrap();
        assert!(asked.contains("filter.issue.id=abc"), "{asked}");
        assert!(
            asked.contains("filter.version.displayNames=2.4.0"),
            "{asked}"
        );
    }

    #[tokio::test]
    async fn where_it_happens_is_counted_most_first() {
        let (base, _) = answer(
            "200 OK",
            json!({"groups": [
                {"operatingSystem": {"displayName": "Android (13)"}, "metrics": [{"eventsCount": "2"}]},
                {"operatingSystem": {"displayName": "Android (12)"}, "metrics": [{"eventsCount": "0"}]},
                {"operatingSystem": {"displayName": "Android (14)"}, "metrics": [{"eventsCount": "5"}]},
            ]}),
        )
        .await;
        let http = reqwest::Client::new();
        let found = app(&http, &base)
            .issue_by(span(), OF, By::System)
            .await
            .unwrap();
        let names: Vec<_> = found.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["Android (14)", "Android (13)"]);
    }

    #[tokio::test]
    async fn an_id_never_reaches_another_address() {
        let http = reqwest::Client::new();
        let app = app(&http, "http://127.0.0.1:9");
        for id in ["", "../reports/topIssues", "a?b", "a/b"] {
            assert!(matches!(
                app.issue(id).await,
                Err(CrashlyticsError::NoSuchApp)
            ));
            assert_eq!(app.event(id).await.unwrap(), None);
        }
    }
}
