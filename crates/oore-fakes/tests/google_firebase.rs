//! The Firebase Management and Crashlytics stand-ins, asked over HTTP the way
//! Google's documents say to ask.
#![cfg(feature = "firebase")]

use std::time::Duration;

use chrono::{DateTime, Days, NaiveTime, SecondsFormat, Utc};
use oore_fakes::google::Google;
use oore_fakes::google::crashlytics::{
    Device, ErrorType, Event, Issue, Os, Signal, State, Version,
};
use oore_fakes::google::firebase::{Platform, Role};
use serde_json::{Value, json};

const CLOUD_PLATFORM: &str = "https://www.googleapis.com/auth/cloud-platform";
const READER: &str = "reader@ci-tools.iam.gserviceaccount.com";
const APP: &str = "1:4242:android:0a1b2c";

/// Trades a service account's signed JWT for an access token, as in
/// <https://developers.google.com/identity/protocols/oauth2/service-account#httprest>.
async fn token(google: &Google, email: &str, scope: &str) -> String {
    let key: Value = serde_json::from_str(&google.service_account(email)).unwrap();
    let now = google.served.shared.clock.now();
    let claims = json!({
        "iss": email,
        "scope": scope,
        "aud": key["token_uri"],
        "iat": now,
        "exp": now + 3600,
    });
    let assertion = jsonwebtoken::encode(
        &jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256),
        &claims,
        &jsonwebtoken::EncodingKey::from_rsa_pem(key["private_key"].as_str().unwrap().as_bytes())
            .unwrap(),
    )
    .unwrap();
    let answer: Value = reqwest::Client::new()
        .post(key["token_uri"].as_str().unwrap())
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", assertion.as_str()),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    answer["access_token"].as_str().unwrap().to_string()
}

/// A Google with one Firebase project, one Android app in it, and a service
/// account of another Cloud project that may read its Crashlytics.
struct Setup {
    google: Google,
    http: reqwest::Client,
    token: String,
}

impl Setup {
    async fn start() -> Self {
        let google = Google::start().await;
        google.firebase.add_project("4242", "shop-prod");
        google
            .firebase
            .add_app("shop-prod", APP, Platform::Android, "com.shop");
        let token = token(&google, READER, CLOUD_PLATFORM).await;
        google.firebase.grant_viewer(READER, "shop-prod");
        Self {
            google,
            http: reqwest::Client::new(),
            token,
        }
    }

    async fn ask(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(&str, &str)],
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.google.served.url))
            .query(query)
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> (u16, Value) {
        self.ask(reqwest::Method::GET, path, query, None).await
    }

    /// A Crashlytics read of the app, which has to work.
    async fn read(&self, under: &str, query: &[(&str, &str)]) -> Value {
        let path = format!("/v1alpha/projects/4242/apps/{APP}/{under}");
        let (status, body) = self.get(&path, query).await;
        assert_eq!(status, 200, "{under}: {body}");
        body
    }

    /// A Crashlytics read of the app that is refused.
    async fn refused(&self, under: &str, query: &[(&str, &str)]) -> (u16, String) {
        let path = format!("/v1alpha/projects/4242/apps/{APP}/{under}");
        let (status, body) = self.get(&path, query).await;
        (
            status,
            body["error"]["status"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
        )
    }

    fn now(&self) -> DateTime<Utc> {
        self.google.served.shared.clock.now_utc()
    }

    /// Noon, `days` days before today, in UTC.
    fn noon(&self, days: u64) -> DateTime<Utc> {
        let day = self.now().date_naive() - Days::new(days);
        day.and_time(NaiveTime::from_hms_opt(12, 0, 0).unwrap())
            .and_utc()
    }

    /// The last seven days up to now, as a report's interval.
    fn week(&self) -> [(String, String); 2] {
        let start = (self.now().date_naive() - Days::new(6))
            .and_time(NaiveTime::MIN)
            .and_utc();
        [
            ("filter.interval.startTime".to_string(), text(start)),
            ("filter.interval.endTime".to_string(), text(self.now())),
        ]
    }
}

fn text(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn with<'a>(
    week: &'a [(String, String); 2],
    more: &[(&'a str, &'a str)],
) -> Vec<(&'a str, &'a str)> {
    let mut query: Vec<(&str, &str)> = week
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();
    query.extend(more);
    query
}

fn names<'a>(groups: &'a Value, of: &str, field: &str) -> Vec<&'a str> {
    groups
        .as_array()
        .map(|groups| {
            groups
                .iter()
                .map(|group| group[of][field].as_str().unwrap_or_default())
                .collect()
        })
        .unwrap_or_default()
}

fn old() -> Version {
    Version::new("2.4.0", "141")
}

fn new() -> Version {
    Version::new("2.5.0", "145")
}

/// A crash with three events of two people, one of them in the old version;
/// an ANR with one event on a phone whose Android Google does not know; a
/// caught error; and nine more people who used the new version yesterday.
fn seed(setup: &Setup) {
    let crashlytics = &setup.google.crashlytics;
    crashlytics.add_issue(
        APP,
        Issue::new(
            "crash1",
            ErrorType::Fatal,
            "cart.dart",
            "Null check operator",
        ),
    );
    crashlytics.add_issue(
        APP,
        Issue::new(
            "anr1",
            ErrorType::Anr,
            "MainActivity.java",
            "Input dispatching timed out",
        ),
    );
    crashlytics.add_issue(
        APP,
        Issue::new(
            "caught1",
            ErrorType::NonFatal,
            "api.dart",
            "SocketException",
        ),
    );
    crashlytics.add_event(APP, "crash1", Event::new(setup.noon(3), &old(), "ana"));
    crashlytics.add_event(APP, "crash1", Event::new(setup.noon(2), &new(), "ana"));
    crashlytics.add_event(APP, "crash1", Event::new(setup.noon(1), &new(), "ben"));
    let mut odd = Event::new(setup.noon(1), &new(), "cho");
    odd.device = Device::new("nothing", "A065");
    odd.os = Os::new("Unknown", "15");
    crashlytics.add_event(APP, "anr1", odd);
    crashlytics.add_event(APP, "caught1", Event::new(setup.noon(1), &new(), "ana"));
    crashlytics.add_users(APP, setup.noon(1), &new(), 9);
    crashlytics.release(APP, &new());
}

#[tokio::test]
async fn a_caller_sees_the_projects_and_apps_it_has_a_role_in() {
    let setup = Setup::start().await;
    let firebase = &setup.google.firebase;
    firebase.add_app("4242", "1:4242:ios:0d0e0f", Platform::Ios, "com.shop.ios");
    firebase.add_app("4242", "1:4242:web:0aa0", Platform::Web, "shop-web");
    firebase.add_app(
        "4242",
        "1:4242:android:0dead0",
        Platform::Android,
        "com.shop.old",
    );
    firebase.name_app(APP, "Shop");
    firebase.remove_app("1:4242:android:0dead0");
    firebase.add_project("77", "someone-elses");

    let (status, projects) = setup.get("/v1beta1/projects", &[("pageSize", "100")]).await;
    assert_eq!(status, 200, "{projects}");
    assert_eq!(
        projects["results"],
        json!([{
            "name": "projects/shop-prod",
            "projectId": "shop-prod",
            "projectNumber": "4242",
            "displayName": "shop-prod",
            "state": "ACTIVE",
            "etag": projects["results"][0]["etag"],
        }])
    );

    // The server gives fewer than asked for, and a token for the rest.
    firebase.set_page_limit(2);
    let path = "/v1beta1/projects/shop-prod:searchApps";
    let (_, first) = setup.get(path, &[("pageSize", "100")]).await;
    assert_eq!(first["apps"].as_array().unwrap().len(), 2);
    assert_eq!(
        first["apps"][0],
        json!({
            "name": format!("projects/shop-prod/androidApps/{APP}"),
            "appId": APP,
            "platform": "ANDROID",
            "namespace": "com.shop",
            "displayName": "Shop",
            "apiKeyId": first["apps"][0]["apiKeyId"],
            "state": "ACTIVE",
        })
    );
    assert!(first["apps"][1].get("displayName").is_none());
    let next = first["nextPageToken"].as_str().expect("a second page");
    // By number as well as by ID, and by the other name of the parameter.
    let (_, second) = setup
        .get("/v1beta1/projects/4242:searchApps", &[("page_token", next)])
        .await;
    assert_eq!(second["apps"][0]["platform"], "WEB");
    assert_eq!(second["apps"].as_array().unwrap().len(), 1);
    assert!(second.get("nextPageToken").is_none());

    let (_, android) = setup
        .get("/v1beta1/projects/-/androidApps/1:4242:android:0a1b2c", &[])
        .await;
    assert_eq!(android["packageName"], "com.shop");
    assert_eq!(android["projectId"], "shop-prod");
}

#[tokio::test]
async fn firebase_refuses_a_caller_it_does_not_know_or_allow() {
    let setup = Setup::start().await;
    let url = format!("{}/v1beta1/projects", setup.google.served.url);
    let bare = setup.http.get(&url).send().await.unwrap();
    assert_eq!(bare.status(), 401);

    let publisher = "https://www.googleapis.com/auth/androidpublisher";
    let narrow = token(&setup.google, READER, publisher).await;
    let scoped: Value = setup
        .http
        .get(&url)
        .bearer_auth(narrow)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        scoped["error"]["details"][0]["reason"],
        "ACCESS_TOKEN_SCOPE_INSUFFICIENT"
    );

    let (status, body) = setup.get("/v1beta1/projects", &[("pagesize", "5")]).await;
    assert_eq!(
        (status, &body["error"]["status"]),
        (400, &json!("INVALID_ARGUMENT"))
    );

    // Without a role the project is not listed, and its apps are not shown.
    setup.google.firebase.revoke(READER, "shop-prod");
    let (_, projects) = setup.get("/v1beta1/projects", &[]).await;
    assert_eq!(projects, json!({ "results": [] }));
    for project in ["shop-prod", "no-such-project"] {
        let path = format!("/v1beta1/projects/{project}:searchApps");
        let (status, body) = setup.get(&path, &[]).await;
        assert_eq!(status, 403, "{body}");
        assert_eq!(
            body["error"]["message"],
            "The caller does not have permission"
        );
    }

    // The API is switched on in the service account's own project.
    setup.google.firebase.enable_api("ci-tools", false);
    let (status, body) = setup.get("/v1beta1/projects", &[]).await;
    assert_eq!(status, 403);
    assert_eq!(body["error"]["details"][0]["reason"], "SERVICE_DISABLED");
    assert_eq!(
        body["error"]["details"][0]["metadata"]["service"],
        "firebase.googleapis.com"
    );
}

#[tokio::test]
async fn crashlytics_says_why_it_refuses() {
    let setup = Setup::start().await;
    seed(&setup);
    let week = setup.week();
    let week = with(&week, &[]);

    assert_eq!(setup.refused("reports/topCrashes", &week).await.0, 404);
    // An Android app has no report of Apple devices.
    assert_eq!(setup.refused("reports/topAppleDevices", &week).await.0, 404);
    assert_eq!(setup.refused("issues/nope", &[]).await.0, 404);
    let bad = [
        (
            "reports/topIssues",
            vec![("filter.interval.startTime", week[0].1)],
        ),
        (
            "reports/topIssues",
            vec![("filter.interval.endTime", week[1].1)],
        ),
        (
            "reports/topIssues",
            vec![("filter.interval.startTime", "yesterday"), week[1]],
        ),
        (
            "reports/topIssues",
            vec![("filter.issue.errorTypes", "CRASH")],
        ),
        (
            "reports/topIssues",
            vec![("filter.version.displayName", "2.5.0 (145)")],
        ),
        ("reports/topIssues", vec![("pageSize", "-1")]),
        ("reports/topVariants", vec![]),
        ("events", vec![]),
        (
            "events",
            vec![("filter.issue.id", "crash1"), ("readMask", "eventId,nope")],
        ),
        ("events:batchGet", vec![]),
    ];
    for (under, query) in bad {
        let refused = setup.refused(under, &query).await;
        assert_eq!(
            refused,
            (400, "INVALID_ARGUMENT".to_string()),
            "{under} {query:?}"
        );
    }
    let too_old = text(setup.now() - chrono::Duration::days(92));
    let query = [("filter.interval.startTime", too_old.as_str()), week[1]];
    assert_eq!(setup.refused("reports/topIssues", &query).await.0, 400);

    // A text that is no app ID, an app nobody registered, a removed app.
    let (status, _) = setup
        .get("/v1alpha/projects/4242/apps/com.shop/reports", &[])
        .await;
    assert_eq!(status, 400);
    let (status, body) = setup
        .get(
            "/v1alpha/projects/4242/apps/1:4242:android:0ffff0/reports",
            &[],
        )
        .await;
    assert_eq!(
        (status, &body["error"]["status"]),
        (404, &json!("NOT_FOUND"))
    );
    setup
        .google
        .firebase
        .add_app("4242", "1:4242:ios:0abc", Platform::Ios, "com.gone");
    setup.google.firebase.remove_app("1:4242:ios:0abc");
    let (status, _) = setup
        .get("/v1alpha/projects/4242/apps/1:4242:ios:0abc/reports", &[])
        .await;
    assert_eq!(status, 404);

    // A viewer reads and does not write.
    let path = format!("/v1alpha/projects/4242/apps/{APP}/issues/crash1");
    let close = Some(json!({ "state": "CLOSED" }));
    let (status, body) = setup.ask(reqwest::Method::PATCH, &path, &[], close).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        body["error"]["message"],
        "The caller does not have permission"
    );
    assert_eq!(
        setup.google.crashlytics.issue_state(APP, "crash1"),
        Some(State::Open)
    );

    setup.google.firebase.revoke(READER, "shop-prod");
    assert_eq!(
        setup.refused("reports/topIssues", &week).await,
        (403, "PERMISSION_DENIED".to_string())
    );
    setup.google.firebase.grant_viewer(READER, "shop-prod");

    // Off in the service account's project, whatever the app's project has.
    setup.google.crashlytics.enable_api("shop-prod", false);
    setup.read("reports/topIssues", &week).await;
    setup.google.crashlytics.enable_api("ci-tools", false);
    let path = format!("/v1alpha/projects/4242/apps/{APP}/reports/topIssues");
    let (status, body) = setup.get(&path, &week).await;
    assert_eq!(status, 403);
    let error = &body["error"];
    assert_eq!(error["status"], "PERMISSION_DENIED");
    let info = &error["details"][0];
    assert_eq!(info["@type"], "type.googleapis.com/google.rpc.ErrorInfo");
    assert_eq!(info["reason"], "SERVICE_DISABLED");
    assert_eq!(info["domain"], "googleapis.com");
    assert_eq!(
        info["metadata"]["service"],
        "firebasecrashlytics.googleapis.com"
    );
    let consumer = info["metadata"]["consumer"].as_str().unwrap();
    assert!(
        consumer.starts_with("projects/") && consumer != "projects/4242",
        "{consumer}"
    );
    let project = consumer.trim_start_matches("projects/");
    assert!(
        error["message"].as_str().unwrap().starts_with(&format!(
            "Firebase Crashlytics API has not been used in project {project} before or it is disabled."
        )),
        "{error}"
    );
}

#[tokio::test]
async fn every_report_counts_the_same_events() {
    let setup = Setup::start().await;
    seed(&setup);
    let week = setup.week();

    // Crashes and ANRs, most events first. A count is a string.
    let fatal = [
        ("filter.issue.errorTypes", "FATAL"),
        ("filter.issue.errorTypes", "ANR"),
    ];
    let issues = setup.read("reports/topIssues", &with(&week, &fatal)).await;
    assert_eq!(
        issues["name"],
        format!("projects/4242/apps/{APP}/reports/topIssues")
    );
    assert_eq!(issues["totalSize"], 2);
    assert_eq!(names(&issues["groups"], "issue", "id"), ["crash1", "anr1"]);
    let crash = &issues["groups"][0];
    assert_eq!(crash["metrics"].as_array().unwrap().len(), 1);
    assert_eq!(crash["metrics"][0]["eventsCount"], "3");
    assert_eq!(crash["metrics"][0]["impactedUsersCount"], "2");
    assert_eq!(crash["issue"]["errorType"], "FATAL");
    assert_eq!(crash["issue"]["firstSeenVersion"], "2.4.0");
    assert_eq!(crash["issue"]["lastSeenVersion"], "2.5.0");
    // A field with nothing in it is not there at all.
    assert!(crash["issue"].get("signals").is_none());
    assert!(crash["issue"].get("notesCount").is_none());

    // Narrowed to a version, by its display name.
    let in_old = [("filter.version.displayNames", "2.4.0 (141)")];
    let issues = setup.read("reports/topIssues", &with(&week, &in_old)).await;
    assert_eq!(names(&issues["groups"], "issue", "id"), ["crash1"]);
    assert_eq!(issues["groups"][0]["metrics"][0]["eventsCount"], "1");
    let by_name_only = [("filter.version.displayNames", "2.4.0")];
    let issues = setup
        .read("reports/topIssues", &with(&week, &by_name_only))
        .await;
    assert!(issues.get("groups").is_none(), "{issues}");

    // Versions: a build is a version of its own.
    let versions = setup.read("reports/topVersions", &with(&week, &[])).await;
    assert_eq!(
        names(&versions["groups"], "version", "displayName"),
        ["2.5.0 (145)", "2.4.0 (141)"]
    );
    let newest = &versions["groups"][0];
    assert_eq!(newest["version"]["displayVersion"], "2.5.0");
    assert_eq!(newest["version"]["buildVersion"], "145");
    assert_eq!(newest["metrics"][0]["eventsCount"], "4");
    // ana, ben and cho crashed; user-0 to user-8 did not.
    assert_eq!(newest["metrics"][0]["totalUsersCount"], "12");
    assert_eq!(newest["metrics"][0]["impactedUsersCount"], "3");
    assert_eq!(newest["metrics"][0]["crashFreeUsersPercentage"], 75.0);
    let released = setup
        .read("reports/releaseVersions", &with(&week, &[]))
        .await;
    assert_eq!(
        names(&released["groups"], "version", "displayName"),
        ["2.5.0 (145)"]
    );
    assert_eq!(
        released["groups"][0]["version"]["tracks"][0]["type"],
        "TRACK_TYPE_PROD"
    );

    // By day: the whole time first, then each UTC day, cut to the interval.
    let by_day = [
        ("granularity", "TIME_GRANULARITY_DAY"),
        ("filter.issue.id", "crash1"),
    ];
    let summary = setup
        .read("reports/appSummary", &with(&week, &by_day))
        .await;
    let days = summary["groups"][0]["metrics"].as_array().unwrap();
    assert_eq!(days.len(), 8);
    assert_eq!(days[0]["startTime"], week[0].1.as_str());
    assert_eq!(days[0]["endTime"], week[1].1.as_str());
    assert_eq!(days[0]["eventsCount"], "3");
    assert_eq!(days[1]["startTime"], week[0].1.as_str());
    assert_eq!(days[7]["endTime"], week[1].1.as_str());
    let events: Vec<&str> = days[1..]
        .iter()
        .map(|day| day["eventsCount"].as_str().unwrap_or("-"))
        .collect();
    assert_eq!(events, ["-", "-", "-", "1", "1", "1", "-"]);
    let day = DateTime::parse_from_rfc3339(days[4]["startTime"].as_str().unwrap()).unwrap();
    assert_eq!(
        day.with_timezone(&Utc),
        setup.noon(3) - chrono::Duration::hours(12)
    );

    // Where it happens. Google does not know every maker's Android.
    let systems = setup
        .read("reports/topOperatingSystems", &with(&week, &[]))
        .await;
    assert_eq!(
        names(&systems["groups"], "operatingSystem", "displayName"),
        ["Android (15)", "Unknown (15)"]
    );
    let unknown = [("filter.operatingSystem.displayNames", "Unknown (15)")];
    let devices = setup
        .read("reports/topAndroidDevices", &with(&week, &unknown))
        .await;
    assert_eq!(
        names(&devices["groups"], "device", "displayName"),
        ["nothing (A065)"]
    );
    assert!(
        devices["groups"][0]["device"]
            .get("marketingName")
            .is_none()
    );

    // Without an interval a report is of the last seven days.
    let default = setup.read("reports/topIssues", &[]).await;
    assert_eq!(default["groups"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn top_issues_are_the_open_ones_unless_asked_and_a_closed_one_comes_back() {
    let setup = Setup::start().await;
    seed(&setup);
    let crashlytics = &setup.google.crashlytics;
    let week = setup.week();
    crashlytics.set_issue_state(APP, "crash1", State::Closed);

    let open = setup.read("reports/topIssues", &with(&week, &[])).await;
    assert_eq!(names(&open["groups"], "issue", "id"), ["anr1", "caught1"]);
    let closed = [("filter.issue.states", "CLOSED")];
    let closed = setup.read("reports/topIssues", &with(&week, &closed)).await;
    assert_eq!(names(&closed["groups"], "issue", "id"), ["crash1"]);
    let regressed = [("filter.issue.signals", "SIGNAL_REGRESSED")];
    let none = setup
        .read("reports/topIssues", &with(&week, &regressed))
        .await;
    assert!(none.get("groups").is_none());

    // It crashes again: Crashlytics opens it and marks it.
    let newer = Version::new("2.6.0", "150");
    crashlytics.add_event(
        APP,
        "crash1",
        Event::new(setup.noon(0) - chrono::Duration::hours(12), &newer, "dee"),
    );
    assert_eq!(
        crashlytics.issue_signals(APP, "crash1"),
        [Signal::Regressed]
    );
    let back = setup
        .read("reports/topIssues", &with(&week, &regressed))
        .await;
    assert_eq!(names(&back["groups"], "issue", "id"), ["crash1"]);
    assert_eq!(back["groups"][0]["issue"]["state"], "OPEN");
    assert_eq!(
        back["groups"][0]["issue"]["signals"],
        json!([{ "signal": "SIGNAL_REGRESSED" }])
    );
    assert_eq!(back["groups"][0]["issue"]["lastSeenVersion"], "2.6.0");
}

#[tokio::test]
async fn an_event_is_found_by_the_end_of_its_name_and_not_by_its_event_id() {
    let mut setup = Setup::start().await;
    let crashlytics = setup.google.crashlytics.clone();
    crashlytics.add_issue(
        APP,
        Issue::new("crash1", ErrorType::Fatal, "cart.dart", "Null check"),
    );
    let mut whole = Event::new(setup.noon(1), &new(), "ana");
    whole.user = Some("customer-7".to_string());
    whole.detail = json!({
        "memory": { "used": 2048, "free": 0 },
        "customKeys": { "screen": "checkout", "coupon": "" },
        "exceptions": [{
            "type": "java.lang.IllegalStateException",
            "exceptionMessage": "Null check operator used on a null value",
            "blamed": true,
            "frames": [
                { "symbol": "Cart.pay", "file": "cart.dart", "line": 88, "owner": "DEVELOPER", "blamed": true },
                { "symbol": "main", "line": 0, "blamed": false },
            ],
        }],
    });
    let added = crashlytics.add_event(APP, "crash1", whole);
    let older = crashlytics.add_event(APP, "crash1", Event::new(setup.noon(2), &old(), "ben"));
    let mut counted_only = Event::new(setup.noon(1), &new(), "cho");
    counted_only.details_kept = false;
    let dropped = crashlytics.add_event(APP, "crash1", counted_only);

    assert_eq!(
        added.name,
        format!("projects/4242/apps/{APP}/events/{}", added.id)
    );
    assert!(
        added.id.ends_with(&format!("_{}", added.event_id)),
        "{added:?}"
    );

    // Newest first, a page at a time, only the fields asked for.
    let mask = "eventId,name,event_time,version,operatingSystem.displayName";
    let query = [
        ("filter.issue.id", "crash1"),
        ("pageSize", "1"),
        ("readMask", mask),
    ];
    let first = setup.read("events", &query).await;
    assert_eq!(
        first["events"],
        json!([{
            "name": added.name,
            "eventId": added.event_id,
            "eventTime": text(setup.noon(1)),
            "version": { "displayName": "2.5.0 (145)", "displayVersion": "2.5.0", "buildVersion": "145" },
            "operatingSystem": { "displayName": "Android (15)" },
        }])
    );
    let next = first["nextPageToken"].as_str().expect("a second page");
    let mut second = query.to_vec();
    second.push(("pageToken", next));
    let second = setup.read("events", &second).await;
    assert_eq!(second["events"][0]["name"], older.name.as_str());
    // The report that was counted and not kept is in no list.
    assert!(second.get("nextPageToken").is_none(), "{second}");
    // A token is for the same filters only.
    let other = [
        ("filter.issue.id", "anr1"),
        ("pageSize", "1"),
        ("pageToken", next),
    ];
    assert_eq!(setup.refused("events", &other).await.0, 400);

    // By its whole name. The project may be `-`.
    let short = format!("projects/-/apps/{APP}/events/{}", added.id);
    for name in [added.name.as_str(), short.as_str()] {
        let found = setup.read("events:batchGet", &[("names", name)]).await;
        let event = &found["events"][0];
        assert_eq!(event["name"], added.name.as_str());
        assert_eq!(event["issue"]["id"], "crash1");
        assert_eq!(event["user"]["id"], "customer-7");
        assert_eq!(event["platform"], "ANDROID");
        assert_eq!(event["bundleOrPackage"], "com.shop");
        // An int64 is a string, and a zero or a false is not there.
        assert_eq!(event["memory"], json!({ "used": "2048" }));
        let frames = &event["exceptions"][0]["frames"];
        assert_eq!(frames[0]["line"], "88");
        assert_eq!(frames[1], json!({ "symbol": "main" }));
        // The entries of a map stay, empty or not.
        assert_eq!(
            event["customKeys"],
            json!({ "screen": "checkout", "coupon": "" })
        );
    }

    // By the event ID alone, by a report that was not kept: nothing.
    let by_event_id = format!("projects/4242/apps/{APP}/events/{}", added.event_id);
    for name in [by_event_id.as_str(), dropped.name.as_str()] {
        let found = setup.read("events:batchGet", &[("names", name)]).await;
        assert_eq!(found, json!({}), "{name}");
    }
    // A name of another app fails the whole request.
    let foreign = format!("projects/4242/apps/1:4242:ios:0d0e0f/events/{}", added.id);
    let mixed = [("names", added.name.as_str()), ("names", foreign.as_str())];
    assert_eq!(setup.refused("events:batchGet", &mixed).await.0, 400);
    assert_eq!(
        setup
            .refused("events:batchGet", &[("names", added.id.as_str())])
            .await
            .0,
        400
    );

    // After 90 days Google no longer has it.
    setup
        .google
        .served
        .shared
        .clock
        .advance(Duration::from_secs(91 * 24 * 3600));
    setup.token = token(&setup.google, READER, CLOUD_PLATFORM).await;
    let gone = setup
        .read("events:batchGet", &[("names", added.name.as_str())])
        .await;
    assert_eq!(gone, json!({}));
}

#[tokio::test]
async fn an_admin_closes_an_issue_and_leaves_notes() {
    let setup = Setup::start().await;
    seed(&setup);
    let crashlytics = &setup.google.crashlytics;
    let mut second = Event::new(setup.noon(1), &new(), "eli");
    second.variant = Some("variant-b".to_string());
    crashlytics.add_event(APP, "crash1", second);
    setup
        .google
        .firebase
        .grant(READER, "shop-prod", Role::CrashlyticsAdmin);
    let path = format!("/v1alpha/projects/4242/apps/{APP}/issues/crash1");

    let issue = setup.read("issues/crash1", &[]).await;
    assert_eq!(
        issue["name"],
        format!("projects/4242/apps/{APP}/issues/crash1")
    );
    assert_eq!(issue["state"], "OPEN");
    assert_eq!(issue["variants"].as_array().unwrap().len(), 2);
    assert_eq!(issue["variants"][0]["id"], "crash1");
    assert!(issue["sampleEvent"].as_str().unwrap().contains("/events/"));
    assert!(issue.get("stateUpdateTime").is_none());

    let wrong_mask = [("updateMask", "title")];
    let body = Some(json!({ "state": "CLOSED", "title": "renamed" }));
    let (status, _) = setup
        .ask(reqwest::Method::PATCH, &path, &wrong_mask, body.clone())
        .await;
    assert_eq!(status, 400);
    let mask = [("updateMask", "state")];
    let (status, closed) = setup.ask(reqwest::Method::PATCH, &path, &mask, body).await;
    assert_eq!(status, 200, "{closed}");
    assert_eq!(closed["state"], "CLOSED");
    assert_eq!(closed["title"], "cart.dart");
    assert!(closed["stateUpdateTime"].is_string());
    assert_eq!(crashlytics.issue_state(APP, "crash1"), Some(State::Closed));

    let notes = format!("{path}/notes");
    for body in ["Fixed in 2.5.1", "Seen again by support"] {
        let note = Some(json!({ "body": body }));
        let (status, made) = setup.ask(reqwest::Method::POST, &notes, &[], note).await;
        assert_eq!(status, 200, "{made}");
        assert_eq!(made["author"], READER);
    }
    let listed = setup
        .read("issues/crash1/notes", &[("pageSize", "1")])
        .await;
    assert_eq!(listed["notes"][0]["body"], "Seen again by support");
    assert!(listed["nextPageToken"].is_string());
    assert_eq!(setup.read("issues/crash1", &[]).await["notesCount"], "2");
    let name = listed["notes"][0]["name"].as_str().unwrap();
    let (status, _) = setup
        .ask(
            reqwest::Method::DELETE,
            &format!("/v1alpha/{name}"),
            &[],
            None,
        )
        .await;
    assert_eq!(status, 200);
    let left: Vec<_> = crashlytics
        .notes(APP, "crash1")
        .into_iter()
        .map(|note| note.body)
        .collect();
    assert_eq!(left, ["Fixed in 2.5.1"]);
}

#[tokio::test]
async fn a_page_token_lives_ten_minutes_and_a_report_holds_a_hundred_groups() {
    let setup = Setup::start().await;
    let crashlytics = &setup.google.crashlytics;
    for index in 0..130 {
        let id = format!("issue{index:03}");
        crashlytics.add_issue(APP, Issue::new(&id, ErrorType::Fatal, "main.dart", &id));
        crashlytics.add_event(APP, &id, Event::new(setup.noon(1), &new(), "ana"));
    }
    let week = setup.week();
    let default = setup.read("reports/topIssues", &with(&week, &[])).await;
    assert_eq!(default["groups"].as_array().unwrap().len(), 25);
    let most = setup
        .read("reports/topIssues", &with(&week, &[("pageSize", "500")]))
        .await;
    assert_eq!(most["groups"].as_array().unwrap().len(), 100);
    assert_eq!(most["totalSize"], 130);
    let next = most["nextPageToken"].as_str().unwrap();
    let rest = [("pageSize", "500"), ("pageToken", next)];
    let rest_of = setup.read("reports/topIssues", &with(&week, &rest)).await;
    assert_eq!(rest_of["groups"].as_array().unwrap().len(), 30);
    assert!(rest_of.get("nextPageToken").is_none());

    setup
        .google
        .served
        .shared
        .clock
        .advance(Duration::from_secs(11 * 60));
    assert_eq!(
        setup
            .refused("reports/topIssues", &with(&week, &rest))
            .await
            .0,
        400
    );
}
