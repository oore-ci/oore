//! Oore's Firebase and Crashlytics client against the Google stand-in, which
//! answers as Google's documents say and not as this client expects.
//!
//! One stand-in serves the whole binary. Each test has a Firebase project, an
//! app and a service account of its own, so the tests run side by side. No
//! test moves the stand-in's clock.

use std::sync::OnceLock;

use chrono::{DateTime, Days, NaiveDate, NaiveTime, Utc};
use oore_contract::service_urls::{Service, use_stand_in};
use oore_fakes::google::Google;
use oore_fakes::google::crashlytics::{
    Device, ErrorType, Event, Issue, Os, Signal, State, Version,
};
use oore_fakes::google::firebase::Platform;
use oore_google_play::crashlytics::crash::{By, Count, Of};
use oore_google_play::crashlytics::{
    CRASHLYTICS_SCOPE, Crashlytics, CrashlyticsError, Kind, Listed, Span,
};
use serde_json::json;

/// The stand-in, on a thread whose runtime outlives every test's own.
fn google() -> &'static Google {
    static GOOGLE: OnceLock<Google> = OnceLock::new();
    GOOGLE.get_or_init(|| {
        let (started, google) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("a runtime for the stand-in");
            runtime.block_on(async {
                started
                    .send(Google::start().await)
                    .expect("the tests wait for the stand-in");
                std::future::pending::<()>().await
            });
        });
        let google = google.recv().expect("the stand-in starts");
        assert!(
            use_stand_in(Service::GoogleApis, &google.served.url),
            "this process already talks to another Google"
        );
        google
    })
}

/// A Firebase project with one app, and a service account of another Google
/// Cloud project that holds the Crashlytics Viewer role in it.
struct Fixture {
    google: &'static Google,
    http: reqwest::Client,
    /// The Firebase project's ID.
    project: String,
    /// The ID of the Google Cloud project the service account is in.
    tools: String,
    email: String,
    app: String,
    token: String,
}

impl Fixture {
    async fn start(number: u32, platform: Platform) -> Self {
        let google = google();
        let project = format!("shop-{number}");
        let tools = format!("tools-{number}");
        let email = format!("ci@{tools}.iam.gserviceaccount.com");
        let (kind, namespace) = match platform {
            Platform::Ios => ("ios", "com.shop.ios"),
            _ => ("android", "com.shop"),
        };
        let app = format!("1:{number}:{kind}:0a1b2c");
        google.firebase.add_project(&number.to_string(), &project);
        google.firebase.add_app(&project, &app, platform, namespace);
        google.firebase.grant_viewer(&email, &project);
        let http = reqwest::Client::new();
        let key = google.service_account(&email);
        let token = oore_google_play::access_token_with_scope(&http, &key, CRASHLYTICS_SCOPE)
            .await
            .expect("the stand-in issues a token for Oore's own request");
        Self {
            google,
            http,
            project,
            tools,
            email,
            app,
            token,
        }
    }

    fn crashlytics(&self) -> Crashlytics<'_> {
        Crashlytics::new(&self.http, &self.token, &self.app)
    }

    fn add_issue(&self, id: &str, error_type: ErrorType, title: &str) {
        let issue = Issue::new(id, error_type, title, "what went wrong");
        self.google.crashlytics.add_issue(&self.app, issue);
    }

    fn add(&self, issue: &str, event: Event) -> oore_fakes::google::crashlytics::Added {
        self.google.crashlytics.add_event(&self.app, issue, event)
    }
}

fn day(days: u64) -> NaiveDate {
    Utc::now().date_naive() - Days::new(days)
}

/// Noon in UTC, `days` days before today.
fn noon(days: u64) -> DateTime<Utc> {
    day(days)
        .and_time(NaiveTime::from_hms_opt(12, 0, 0).expect("noon"))
        .and_utc()
}

/// An event of `installation`, `days` days ago at noon.
fn crash(days: u64, version: &Version, installation: &str) -> Event {
    Event::new(noon(days), version, installation)
}

/// The last seven days up to now, as the daemon asks for them.
fn week() -> Span {
    Span {
        start: day(6).and_time(NaiveTime::MIN).and_utc(),
        end: Utc::now(),
    }
}

fn old() -> Version {
    Version::new("2.4.0", "141")
}

fn new() -> Version {
    Version::new("2.5.0", "145")
}

/// A crash with three events of two people, one in the old version; an ANR
/// on a phone whose Android Google does not know; a caught error; and nine
/// more people on the new version, which is released.
fn seed(fixture: &Fixture) {
    fixture.add_issue("crash1", ErrorType::Fatal, "cart.dart");
    fixture.add_issue("anr1", ErrorType::Anr, "MainActivity.java");
    fixture.add_issue("caught1", ErrorType::NonFatal, "api.dart");
    fixture.add("crash1", crash(3, &old(), "ana"));
    fixture.add("crash1", crash(2, &new(), "ana"));
    fixture.add("crash1", crash(1, &new(), "ben"));
    let mut odd = crash(1, &new(), "cho");
    odd.device = Device::new("nothing", "A065");
    odd.os = Os::new("Unknown", "15");
    fixture.add("anr1", odd);
    fixture.add("caught1", crash(1, &new(), "ana"));
    let crashlytics = &fixture.google.crashlytics;
    crashlytics.add_users(&fixture.app, noon(1), &new(), 9);
    crashlytics.release(&fixture.app, &new());
}

#[tokio::test]
async fn the_apps_of_a_project_are_found_without_their_ids() {
    let fixture = Fixture::start(1001, Platform::Android).await;
    let firebase = &fixture.google.firebase;
    firebase.name_app(&fixture.app, "Shop");
    firebase.add_app("1001", "1:1001:ios:0d0e0f", Platform::Ios, "com.shop.ios");
    firebase.add_app("1001", "1:1001:web:0aa0", Platform::Web, "shop-web");
    firebase.add_app(
        "1001",
        "1:1001:android:0dead0",
        Platform::Android,
        "com.gone",
    );
    firebase.remove_app("1:1001:android:0dead0");

    let mut apps = oore_google_play::firebase::list_apps(&fixture.http, &fixture.token)
        .await
        .unwrap();
    apps.sort_by(|one, other| one.app_id.cmp(&other.app_id));
    let found: Vec<_> = apps
        .iter()
        .map(|app| {
            (
                app.platform.as_str(),
                app.app_id.as_str(),
                app.identifier.as_str(),
                app.name.as_deref(),
                app.project.as_str(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [
            (
                "android",
                fixture.app.as_str(),
                "com.shop",
                Some("Shop"),
                "shop-1001"
            ),
            (
                "ios",
                "1:1001:ios:0d0e0f",
                "com.shop.ios",
                None,
                "shop-1001"
            ),
        ]
    );
}

/// Google sends at most 100 apps a page and a `nextPageToken` for the rest:
/// <https://firebase.google.com/docs/reference/firebase-management/rest/v1beta1/projects/searchApps>
#[tokio::test]
async fn every_app_of_a_project_with_more_than_a_page_of_them_is_found() {
    let fixture = Fixture::start(1002, Platform::Android).await;
    for index in 0..120 {
        let app = format!("1:1002:android:{index:06x}");
        let package = format!("com.shop.flavor{index}");
        fixture
            .google
            .firebase
            .add_app("1002", &app, Platform::Android, &package);
    }
    let apps = oore_google_play::firebase::list_apps(&fixture.http, &fixture.token)
        .await
        .unwrap();
    assert_eq!(apps.len(), 121);
}

#[tokio::test]
async fn a_service_account_without_a_role_sees_no_apps() {
    let fixture = Fixture::start(1003, Platform::Android).await;
    fixture
        .google
        .firebase
        .revoke(&fixture.email, &fixture.project);
    let apps = oore_google_play::firebase::list_apps(&fixture.http, &fixture.token)
        .await
        .unwrap();
    assert!(apps.is_empty(), "{apps:?}");

    fixture.google.firebase.enable_api(&fixture.tools, false);
    let error = oore_google_play::firebase::list_apps(&fixture.http, &fixture.token)
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Firebase Management API has not been used"),
        "{error}"
    );
}

#[tokio::test]
async fn versions_have_their_users_and_crash_free_rates() {
    let fixture = Fixture::start(1004, Platform::Android).await;
    seed(&fixture);
    let api = fixture.crashlytics();

    let in_use = api.versions(week()).await.unwrap();
    let found: Vec<_> = in_use
        .iter()
        .map(|version| (version.name.as_str(), version.build.as_str(), version.users))
        .collect();
    assert_eq!(found, [("2.5.0", "145", Some(12))]);
    assert_eq!(in_use[0].sessions, Some(13));
    assert_eq!(in_use[0].crash_free_users, Some(0.75));

    let all = api.all_versions(week()).await.unwrap();
    let found: Vec<_> = all
        .iter()
        .map(|version| (version.name.as_str(), version.build.as_str(), version.users))
        .collect();
    assert_eq!(
        found,
        [("2.5.0", "145", Some(12)), ("2.4.0", "141", Some(1))]
    );

    let whole = api.app(week()).await.unwrap();
    assert_eq!(whole.users, Some(12));
    assert_eq!(whole.crash_free_users, Some(0.75));
}

#[tokio::test]
#[ignore = "inferred, not confirmed on a real app: protobuf JSON leaves a zero out, so 0% crash-free arrives as no field and Oore shows no rate, https://protobuf.dev/programming-guides/json/"]
async fn a_version_everyone_crashed_in_is_crash_free_for_nobody() {
    let fixture = Fixture::start(1005, Platform::Android).await;
    fixture.add_issue("crash1", ErrorType::Fatal, "cart.dart");
    fixture.add("crash1", crash(1, &new(), "ana"));
    let all = fixture.crashlytics().all_versions(week()).await.unwrap();
    assert_eq!(all[0].users, Some(1));
    assert_eq!(all[0].crash_free_users, Some(0.0));
}

#[tokio::test]
async fn use_by_day_leaves_out_the_entry_for_the_whole_time() {
    let fixture = Fixture::start(1006, Platform::Android).await;
    seed(&fixture);
    let api = fixture.crashlytics();

    let versions = api.version_days(week()).await.unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(
        (versions[0].name.as_str(), versions[0].build.as_str()),
        ("2.5.0", "145")
    );
    let users: Vec<_> = versions[0]
        .users
        .iter()
        .map(|(day, users)| (*day, *users))
        .collect();
    assert_eq!(users, [(day(2), 1), (day(1), 12)]);

    let all = api.all_version_days(week()).await.unwrap();
    let old_days: Vec<_> = all
        .iter()
        .find(|version| version.build == "141")
        .map(|version| version.users.keys().copied().collect())
        .unwrap_or_default();
    assert_eq!(old_days, [day(3)]);

    let app = api.app_days(week()).await.unwrap();
    let days: Vec<_> = app
        .iter()
        .filter(|(_, of)| of.users.is_some())
        .map(|(day, of)| (*day, of.users))
        .collect();
    assert_eq!(
        days,
        [(day(3), Some(1)), (day(2), Some(1)), (day(1), Some(12))]
    );
    assert_eq!(app[&day(1)].crash_free_users, Some(0.75));
}

#[tokio::test]
async fn issues_are_listed_by_kind_by_version_and_by_having_come_back() {
    let fixture = Fixture::start(1007, Platform::Android).await;
    seed(&fixture);
    let api = fixture.crashlytics();

    let crashes = api
        .top_issues(week(), Listed::CrashesAndAnrs)
        .await
        .unwrap();
    let found: Vec<_> = crashes
        .iter()
        .map(|issue| (issue.id.as_str(), issue.kind, issue.events, issue.users))
        .collect();
    assert_eq!(
        found,
        [
            ("crash1", Kind::Crash, Some(3), Some(2)),
            ("anr1", Kind::Anr, Some(1), Some(1)),
        ]
    );
    assert_eq!(crashes[0].title, "cart.dart");
    assert_eq!(crashes[0].first_seen_version.as_deref(), Some("2.4.0"));
    assert_eq!(crashes[0].last_seen_version.as_deref(), Some("2.5.0"));
    assert_eq!(crashes[0].last_seen_at, Some(noon(1)));
    assert!(
        crashes[0]
            .url
            .as_deref()
            .is_some_and(|url| url.starts_with("https://"))
    );

    let caught = api.top_issues(week(), Listed::NonFatals).await.unwrap();
    assert_eq!(caught.len(), 1);
    assert_eq!(
        (caught[0].id.as_str(), caught[0].kind),
        ("caught1", Kind::NonFatal)
    );

    let in_old = api
        .issues(week(), "2.4.0 (141)", Listed::CrashesAndAnrs, false)
        .await
        .unwrap();
    assert_eq!(in_old.len(), 1);
    assert_eq!(
        (in_old[0].id.as_str(), in_old[0].events),
        ("crash1", Some(1))
    );

    // Closed and seen again in a newer version: it has come back.
    let returned = || api.issues(week(), "2.6.0 (150)", Listed::CrashesAndAnrs, true);
    assert!(returned().await.unwrap().is_empty());
    let crashlytics = &fixture.google.crashlytics;
    crashlytics.set_issue_state(&fixture.app, "crash1", State::Closed);
    let open = api
        .top_issues(week(), Listed::CrashesAndAnrs)
        .await
        .unwrap();
    assert_eq!(open.len(), 1, "a closed issue is not among the top issues");
    let newer = Version::new("2.6.0", "150");
    fixture.add("crash1", crash(1, &newer, "dee"));
    assert_eq!(
        crashlytics.issue_signals(&fixture.app, "crash1"),
        [Signal::Regressed]
    );
    let back = returned().await.unwrap();
    assert_eq!(back.len(), 1);
    assert_eq!(back[0].id, "crash1");
    assert_eq!(back[0].first_seen_version.as_deref(), Some("2.4.0"));
}

#[tokio::test]
async fn a_listed_report_is_read_whole_by_the_id_oore_keeps_of_it() {
    let fixture = Fixture::start(1008, Platform::Android).await;
    fixture.add_issue("crash1", ErrorType::Fatal, "cart.dart");
    let mut whole = crash(1, &new(), "ana");
    whole.user = Some("customer-7".to_string());
    whole.detail = json!({
        "deviceOrientation": "PORTRAIT",
        "processState": "FOREGROUND",
        "memory": { "used": 2048, "free": 1024 },
        "customKeys": { "screen": "checkout" },
        "logs": [{ "logTime": "2026-12-28T11:59:58Z", "message": "tapped pay" }],
        "breadcrumbs": [{ "eventTime": "2026-12-28T11:59:50Z", "title": "screen_view", "params": { "name": "cart" } }],
        "exceptions": [{
            "type": "java.lang.IllegalStateException",
            "exceptionMessage": "Null check operator used on a null value",
            "blamed": true,
            "frames": [
                { "symbol": "Cart.pay", "file": "cart.dart", "line": 88, "library": "com.shop", "owner": "DEVELOPER", "blamed": true },
                { "symbol": "main", "line": 0 },
            ],
        }],
        "threads": [{ "name": "main", "crashed": true, "frames": [{ "symbol": "poll" }] }],
    });
    let newest = fixture.add("crash1", whole);
    fixture.add("crash1", crash(2, &old(), "ben"));
    let mut counted_only = crash(1, &new(), "cho");
    counted_only.details_kept = false;
    fixture.add("crash1", counted_only);

    let api = fixture.crashlytics();
    let kept = Span {
        start: Utc::now() - Days::new(89),
        end: Utc::now(),
    };
    let of = Of {
        issue: "crash1",
        version: None,
    };
    let listed = api.events(kept, of).await.unwrap();
    let ids: Vec<_> = listed.iter().map(|event| event.id().to_string()).collect();
    assert_eq!(ids.len(), 2, "the report Google did not keep is in no list");
    assert_eq!(ids[0], newest.id, "newest first");
    assert_eq!(listed[0].event_id, newest.event_id);
    assert_eq!(listed[0].event_time, Some(noon(1)));
    assert_eq!(listed[0].version.display_version, "2.5.0");
    assert_eq!(listed[0].version.build_version, "145");
    assert_eq!(listed[0].device.shown(), "Google Pixel 8");
    assert_eq!(listed[0].operating_system.display_name, "Android (15)");
    assert!(
        listed[0].exceptions.is_empty(),
        "a list has no stack traces"
    );

    let in_old = Of {
        version: Some("2.4.0 (141)"),
        ..of
    };
    assert_eq!(api.events(kept, in_old).await.unwrap().len(), 1);

    // The bug of 29 December: Google finds a report by the end of its name.
    let event = api
        .event(listed[0].id())
        .await
        .unwrap()
        .expect("the whole report");
    assert_eq!(event.name, newest.name);
    assert_eq!(event.user.id, "customer-7");
    assert_eq!(event.device_orientation, "PORTRAIT");
    assert_eq!(event.process_state, "FOREGROUND");
    assert_eq!(
        (event.memory.used, event.memory.free),
        (Count(Some(2048)), Count(Some(1024)))
    );
    assert_eq!(event.custom_keys["screen"], "checkout");
    assert_eq!(event.logs[0].message, "tapped pay");
    assert_eq!(event.breadcrumbs[0].title, "screen_view");
    let thrown = &event.exceptions[0];
    assert_eq!(thrown.r#type, "java.lang.IllegalStateException");
    assert!(thrown.blamed);
    assert_eq!(thrown.frames[0].line, Count(Some(88)));
    assert_eq!(thrown.frames[0].owner, "DEVELOPER");
    assert_eq!(thrown.frames[1].line, Count(None));
    assert!(event.threads[0].crashed);

    // Its `eventId` is half of that, and finds nothing.
    assert_ne!(event.event_id, event.id());
    assert_eq!(api.event(&event.event_id).await.unwrap(), None);
    assert_eq!(api.event("0000_1").await.unwrap(), None);
}

#[tokio::test]
async fn a_crash_says_where_and_when_it_happens() {
    let fixture = Fixture::start(1009, Platform::Android).await;
    seed(&fixture);
    // The same Android, once as Google knows it and once as it does not.
    let mut known = crash(1, &new(), "dee");
    known.os = Os::new("Android", "15");
    fixture.add("anr1", known.clone());
    fixture.add("anr1", known);
    let api = fixture.crashlytics();

    let issue = api.issue("crash1").await.unwrap();
    assert_eq!(issue.id, "crash1");
    assert_eq!(issue.kind(), Kind::Crash);
    assert_eq!(issue.state, "OPEN");
    assert!(issue.signals.is_empty());
    assert_eq!(issue.first_seen_version.as_deref(), Some("2.4.0"));
    assert_eq!(issue.first_seen_time, Some(noon(3)));
    assert_eq!(issue.last_seen_time, Some(noon(1)));
    assert!(matches!(
        api.issue("nope").await,
        Err(CrashlyticsError::NoSuchApp)
    ));

    let of = Of {
        issue: "crash1",
        version: None,
    };
    let (whole, days) = api.issue_days(week(), of).await.unwrap();
    assert_eq!((whole.events, whole.devices), (Some(3), Some(2)));
    let events: Vec<_> = days
        .iter()
        .map(|(day, reach)| (*day, reach.events))
        .collect();
    assert_eq!(
        events[3..6],
        [(day(3), Some(1)), (day(2), Some(1)), (day(1), Some(1))]
    );
    assert!(
        days.values()
            .all(|reach| reach.events.is_none_or(|events| events == 1))
    );

    let versions = api.issue_by(week(), of, By::Version).await.unwrap();
    let found: Vec<_> = versions
        .iter()
        .map(|(name, reach)| (name.as_str(), reach.events, reach.devices))
        .collect();
    assert_eq!(
        found,
        [
            ("2.5.0 (145)", Some(2), Some(2)),
            ("2.4.0 (141)", Some(1), Some(1))
        ]
    );

    let anr = Of {
        issue: "anr1",
        version: None,
    };
    let systems = api.issue_by(week(), anr, By::System).await.unwrap();
    assert_eq!(systems.len(), 1, "{systems:?}");
    assert_eq!(systems[0].0, "Android (15)");
    assert_eq!(systems[0].1.events, Some(3));
    let devices = api.issue_by(week(), anr, By::Device).await.unwrap();
    let found: Vec<_> = devices
        .iter()
        .map(|(name, reach)| (name.as_str(), reach.events))
        .collect();
    assert_eq!(
        found,
        [("Google Pixel 8", Some(2)), ("nothing A065", Some(1))]
    );
}

#[tokio::test]
async fn an_apple_app_is_counted_by_its_own_devices() {
    let fixture = Fixture::start(1010, Platform::Ios).await;
    fixture.add_issue("crash1", ErrorType::Fatal, "CartView.swift");
    let mut event = crash(1, &Version::new("3.1", "88"), "ana");
    event.device = Device::new("Apple", "iPhone16,1").known_as("Apple", "iPhone 15 Pro");
    event.os = Os::new("iOS", "18.1");
    event.detail = json!({
        "errors": [{ "title": "NSCocoaErrorDomain", "code": 4, "frames": [{ "symbol": "pay()" }] }],
    });
    let added = fixture.add("crash1", event);
    let api = fixture.crashlytics();
    let of = Of {
        issue: "crash1",
        version: None,
    };
    let devices = api.issue_by(week(), of, By::Device).await.unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].0, "Apple iPhone 15 Pro");
    let systems = api.issue_by(week(), of, By::System).await.unwrap();
    assert_eq!(systems[0].0, "iOS (18.1)");
    let whole = api
        .event(&added.id)
        .await
        .unwrap()
        .expect("the whole report");
    assert_eq!(whole.errors[0].title, "NSCocoaErrorDomain");
    assert_eq!(whole.errors[0].frames[0].symbol, "pay()");
}

#[tokio::test]
async fn a_refusal_says_what_to_change() {
    let fixture = Fixture::start(1011, Platform::Android).await;
    seed(&fixture);
    let api = fixture.crashlytics();

    let unknown = "1:1011:android:0ffff0";
    let other = Crashlytics::new(&fixture.http, &fixture.token, unknown);
    assert!(matches!(
        other.versions(week()).await,
        Err(CrashlyticsError::NoSuchApp)
    ));
    let no_id = Crashlytics::new(&fixture.http, &fixture.token, "com.shop");
    assert!(matches!(
        no_id.versions(week()).await,
        Err(CrashlyticsError::InvalidAppId)
    ));

    // A token Google does not know is no question of roles.
    let expired = Crashlytics::new(&fixture.http, "ya29.no-such-token", &fixture.app);
    let error = expired.versions(week()).await.unwrap_err();
    assert!(
        matches!(error, CrashlyticsError::SignInRefused(_)),
        "{error}"
    );
    assert!(error.to_string().contains("sign-in (401)"), "{error}");
    assert!(!error.to_string().contains("Viewer role"), "{error}");

    fixture
        .google
        .firebase
        .revoke(&fixture.email, &fixture.project);
    let error = api.versions(week()).await.unwrap_err();
    assert!(matches!(error, CrashlyticsError::NotAllowed(_)), "{error}");
    assert!(error.to_string().contains("Viewer role"), "{error}");
    fixture
        .google
        .firebase
        .grant_viewer(&fixture.email, &fixture.project);
    assert!(api.versions(week()).await.is_ok());

    // The API is off in the project of the service account, which is the
    // one Oore has to name, and not in the app's.
    fixture.google.crashlytics.enable_api(&fixture.tools, false);
    let error = api
        .top_issues(week(), Listed::CrashesAndAnrs)
        .await
        .unwrap_err();
    let CrashlyticsError::ApiOff { project } = &error else {
        panic!("{error}");
    };
    assert_ne!(project, "1011");
    assert!(
        !project.is_empty() && project.bytes().all(|b| b.is_ascii_digit()),
        "{project}"
    );
    assert!(!error.is_transient());
}
