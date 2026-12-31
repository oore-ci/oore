//! This crate's public calls against the Google stand-in of `oore-fakes`,
//! which answers as Google's reference says, not as this crate expects.
//!
//! One stand-in serves the whole binary, because the address Oore uses for
//! Google is fixed once for a process. Each test has its own app and service
//! account, so the tests do not meet.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use oore_contract::service_urls::{Service, use_stand_in};
use oore_fakes::google::Google;
use oore_fakes::google::play::{Release, Status, tiny_bundle};
use oore_fakes::google::reporting::{Issue, IssueKind, MetricSet};
use oore_google_play::{
    CommitOutcome, Listing, ListingImages, LocalizedText, Pace, PlayApiError, PlayEdits,
    PlayVitalsKind, REPORTING_SCOPE, ReleaseStatus, TokenRefused, TrackRelease,
};

/// The runtime of every test and of the stand-in. Oore keeps one upload
/// client for the process, and its connections die with the runtime that
/// opened them, so the tests cannot each have their own.
fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime for the tests")
    })
}

/// The stand-in, which Oore's calls reach from the first test on.
fn google() -> &'static Google {
    static GOOGLE: OnceLock<Google> = OnceLock::new();
    GOOGLE.get_or_init(|| {
        let google = runtime().block_on(Google::start());
        assert!(use_stand_in(Service::GoogleApis, &google.served.url));
        google
    })
}

/// Runs a test on the shared runtime, with the stand-in started.
fn run(test: impl Future<Output = ()>) {
    google();
    runtime().block_on(test);
}

/// One test's app, its service account and a client.
struct Desk {
    google: &'static Google,
    http: reqwest::Client,
    package: String,
    email: String,
    key: String,
}

impl Desk {
    /// An app named after the test, with an account invited to release it
    /// and to view its vitals.
    fn new(test: &str) -> Self {
        let google = google();
        let package = format!("com.example.{test}");
        let email = format!("{test}@stand-in.iam.gserviceaccount.com");
        let key = google.service_account(&email);
        google.play.add_app(&package);
        google.play.grant(&email, &package);
        google.reporting.grant(&email, &package);
        Self {
            google,
            http: reqwest::Client::new(),
            package,
            email,
            key,
        }
    }

    async fn edit(&self) -> PlayEdits<'_> {
        let token = oore_google_play::access_token(&self.http, &self.key)
            .await
            .unwrap();
        PlayEdits::insert(&self.http, &token, &self.package)
            .await
            .unwrap()
    }

    async fn reporting_token(&self) -> String {
        oore_google_play::access_token_with_scope(&self.http, &self.key, REPORTING_SCOPE)
            .await
            .unwrap()
    }

    /// A file of this test's own in the temporary directory.
    fn file(&self, name: &str, content: &[u8]) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "oore-play-stand-in-{}-{}-{name}",
            std::process::id(),
            self.package
        ));
        std::fs::write(&path, content).unwrap();
        path
    }

    /// Changes the release of `version_code` on production as the daemon
    /// does: read the track, change the release's status, put it back.
    async fn change(&self, version_code: i64, status: ReleaseStatus, fraction: Option<f64>) {
        let edits = self.edit().await;
        let track = edits.get_track("production").await.unwrap();
        let mut release = track
            .releases
            .into_iter()
            .find(|release| release.version_codes.contains(&version_code))
            .expect("the release is on the track");
        release.status = status;
        release.user_fraction = fraction;
        edits.update_track("production", &release).await.unwrap();
        assert_eq!(edits.commit().await.unwrap(), CommitOutcome::SentForReview);
    }

    fn production(&self) -> Vec<(Vec<i64>, Status, Option<f64>)> {
        self.google
            .play
            .track(&self.package, "production")
            .into_iter()
            .map(|release| (release.version_codes, release.status, release.user_fraction))
            .collect()
    }
}

fn pace() -> Pace {
    Pace::new(100, Duration::from_secs(1))
}

fn release(version_code: i64, status: ReleaseStatus, user_fraction: Option<f64>) -> TrackRelease {
    TrackRelease {
        name: None,
        version_codes: vec![version_code],
        status,
        user_fraction,
        release_notes: Vec::new(),
        in_app_update_priority: None,
    }
}

fn status_of(error: &anyhow::Error) -> u16 {
    error
        .downcast_ref::<PlayApiError>()
        .unwrap_or_else(|| panic!("not an answer from Play: {error:#}"))
        .status
        .as_u16()
}

#[test]
fn a_whole_release_reaches_its_track() {
    run(async {
        let desk = Desk::new("whole_release");
        let bundle = desk.file("app.aab", &tiny_bundle(&desk.package, 42));
        let mapping = desk.file("mapping.txt", b"com.example.Main -> a:\n");
        // The runner reads the bundle before it uploads it.
        let manifest = oore_google_play::read_aab_manifest(&bundle).unwrap();
        assert_eq!(
            (manifest.package_name.as_str(), manifest.version_code),
            (desk.package.as_str(), 42)
        );

        let edits = desk.edit().await;
        let version_code = edits.upload_bundle(&bundle).await.unwrap();
        assert_eq!(version_code, 42);
        edits.upload_mapping(version_code, &mapping).await.unwrap();
        edits
            .update_listing(&Listing {
                language: "en-US".to_string(),
                title: Some("Example".to_string()),
                short_description: Some("An example.".to_string()),
                ..Listing::default()
            })
            .await
            .unwrap();
        let track = oore_google_play::play_track_name("internal");
        edits
            .update_track(
                &track,
                &TrackRelease {
                    release_notes: vec![LocalizedText {
                        language: "en-US".to_string(),
                        text: "Faster.".to_string(),
                    }],
                    in_app_update_priority: Some(2),
                    ..release(version_code, ReleaseStatus::InProgress, Some(0.25))
                },
            )
            .await
            .unwrap();
        edits.validate().await.unwrap();
        assert!(desk.google.play.track(&desk.package, "internal").is_empty());
        assert_eq!(edits.commit().await.unwrap(), CommitOutcome::SentForReview);

        let play = &desk.google.play;
        let live = play.track(&desk.package, "internal");
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].version_codes, [42]);
        assert_eq!(live[0].status, Status::InProgress);
        assert_eq!(live[0].user_fraction, Some(0.25));
        assert_eq!(
            live[0].release_notes,
            [("en-US".to_string(), "Faster.".to_string())]
        );
        assert_eq!(live[0].in_app_update_priority, Some(2));
        assert_eq!(play.mappings(&desk.package)[0].kind, "proguard");
        let listing = play.listing(&desk.package, "en-US").unwrap();
        assert_eq!(listing.title.as_deref(), Some("Example"));
        assert_eq!(play.committed_edits(&desk.package)[0].by, desk.email);

        // What Oore reads back in a later edit.
        let edits = desk.edit().await;
        let read = edits.get_track(&track).await.unwrap();
        assert_eq!(read.releases[0].version_codes, [42]);
        assert_eq!(read.releases[0].status, ReleaseStatus::InProgress);
        assert_eq!(read.releases[0].user_fraction, Some(0.25));
        assert_eq!(read.releases[0].in_app_update_priority, Some(2));
        assert_eq!(edits.list_bundles().await.unwrap(), [42]);
        let tracks = edits.list_tracks().await.unwrap();
        assert!(tracks.iter().any(|track| track.track == "production"));
        edits.delete().await.unwrap();
        assert!(play.open_edits(&desk.package).is_empty());
        for path in [bundle, mapping] {
            std::fs::remove_file(path).ok();
        }
    });
}

#[test]
fn store_pictures_are_replaced_only_where_they_differ() {
    run(async {
        let desk = Desk::new("pictures");
        let one = desk.file("one.png", b"\x89PNG\r\n\x1a\none");
        let two = desk.file("two.png", b"\x89PNG\r\n\x1a\ntwo");
        let phone = |language: &str, files: &[&PathBuf]| ListingImages {
            language: language.to_string(),
            image_type: "phoneScreenshots",
            files: files
                .iter()
                .map(|&file| (file.clone(), "image/png"))
                .collect(),
        };
        let listing = |language: &str| Listing {
            language: language.to_string(),
            title: Some("Example".to_string()),
            ..Listing::default()
        };
        let shown = |language: &str| -> usize {
            let play = &desk.google.play;
            play.images(&desk.package, language, "phoneScreenshots")
                .len()
        };

        let edits = desk.edit().await;
        for language in ["en-US", "de-DE"] {
            edits.update_listing(&listing(language)).await.unwrap();
            let set = phone(language, &[&one, &two]);
            assert!(edits.replace_images(&set).await.unwrap());
        }
        assert_eq!(shown("en-US"), 0, "nothing is live before the commit");
        edits.commit().await.unwrap();
        assert_eq!((shown("en-US"), shown("de-DE")), (2, 2));

        let edits = desk.edit().await;
        let same = phone("en-US", &[&one, &two]);
        assert!(!edits.replace_images(&same).await.unwrap());
        let swapped = phone("en-US", &[&two, &one]);
        // Google keeps the first picture, and its answer is lost.
        let lost = oore_fakes::Fault::on("POST", "/upload/*/phoneScreenshots").lose_reply();
        desk.google.served.shared.faults.plant(lost.once());
        assert!(edits.replace_images(&swapped).await.unwrap());
        assert!(!edits.replace_images(&swapped).await.unwrap());
        let fewer = phone("en-US", &[&two]);
        assert!(edits.replace_images(&fewer).await.unwrap());
        edits.commit().await.unwrap();
        assert_eq!((shown("en-US"), shown("de-DE")), (1, 2));

        // Google takes pictures for a language without a listing and drops
        // them; Oore must not call that done.
        let edits = desk.edit().await;
        let unknown = phone("fr-FR", &[&one]);
        let error = edits.replace_images(&unknown).await.unwrap_err();
        assert!(format!("{error:#}").contains("fr-FR"), "{error:#}");
        for path in [one, two] {
            std::fs::remove_file(path).ok();
        }
    });
}

#[test]
fn a_staged_rollout_is_halted_resumed_and_completed() {
    run(async {
        let desk = Desk::new("staged_rollout");
        let play = &desk.google.play;
        play.console_release(
            &desk.package,
            "production",
            Release::new(Status::Completed, &[1]),
        );
        play.console_release(&desk.package, "production", Release::staged(2, 0.1));

        desk.change(2, ReleaseStatus::Halted, Some(0.1)).await;
        assert_eq!(
            desk.production(),
            [
                (vec![2], Status::Halted, Some(0.1)),
                (vec![1], Status::Completed, None)
            ]
        );
        desk.change(2, ReleaseStatus::InProgress, Some(0.5)).await;
        assert_eq!(
            desk.production()[0],
            (vec![2], Status::InProgress, Some(0.5))
        );
        desk.change(2, ReleaseStatus::Completed, None).await;
        assert_eq!(desk.production(), [(vec![2], Status::Completed, None)]);
    });
}

#[test]
fn a_commit_play_cannot_send_for_review_is_held() {
    run(async {
        let desk = Desk::new("held_for_review");
        let play = &desk.google.play;
        play.console_release(&desk.package, "beta", Release::staged(3, 0.1));
        play.require_manual_review(&desk.package, true);

        let edits = desk.edit().await;
        edits
            .update_track("beta", &release(3, ReleaseStatus::Completed, None))
            .await
            .unwrap();
        assert_eq!(edits.commit().await.unwrap(), CommitOutcome::HeldForReview);
        let commits = play.committed_edits(&desk.package);
        assert_eq!(commits.len(), 1);
        assert!(!commits[0].sent_for_review);
        assert_eq!(
            play.track(&desk.package, "beta")[0].status,
            Status::Completed
        );
    });
}

#[test]
fn plays_refusals_come_back_as_its_status_and_message() {
    run(async {
        let desk = Desk::new("refusals");
        let play = &desk.google.play;
        let token = oore_google_play::access_token(&desk.http, &desk.key)
            .await
            .unwrap();

        let unknown = PlayEdits::insert(&desk.http, &token, "com.example.not_in_play").await;
        assert_eq!(status_of(&unknown.err().unwrap()), 404);

        play.revoke(&desk.email, &desk.package);
        let uninvited = PlayEdits::insert(&desk.http, &token, &desk.package).await;
        let error = uninvited.err().unwrap();
        assert_eq!(status_of(&error), 403);
        assert!(oore_google_play::is_play_rejection(&error));
        play.grant(&desk.email, &desk.package);

        // A draft app takes draft releases only, and validate says so before
        // anything is committed.
        play.set_draft_app(&desk.package, true);
        let bundle = desk.file("app.aab", &tiny_bundle(&desk.package, 1));
        let edits = desk.edit().await;
        edits.upload_bundle(&bundle).await.unwrap();
        edits
            .update_track("internal", &release(1, ReleaseStatus::Completed, None))
            .await
            .unwrap();
        let error = edits.validate().await.unwrap_err();
        assert_eq!(status_of(&error), 400);
        assert!(
            error
                .to_string()
                .contains("Only releases with status draft"),
            "{error:#}"
        );
        assert_eq!(status_of(&edits.commit().await.unwrap_err()), 400);
        edits.delete().await.unwrap();

        // The same version code cannot be uploaded twice.
        play.set_draft_app(&desk.package, false);
        play.console_release(
            &desk.package,
            "internal",
            Release::new(Status::Completed, &[1]),
        );
        let edits = desk.edit().await;
        let error = edits.upload_bundle(&bundle).await.unwrap_err();
        assert_eq!(status_of(&error), 403);
        std::fs::remove_file(bundle).ok();

        // A deleted key gets no token.
        desk.google.accounts.delete_key(&desk.email);
        let refused = oore_google_play::access_token(&desk.http, &desk.key).await;
        assert!(
            refused
                .err()
                .unwrap()
                .downcast_ref::<TokenRefused>()
                .is_some()
        );
    });
}

#[test]
fn the_crash_rate_of_a_version_is_its_latest_day() {
    run(async {
        let desk = Desk::new("crash_rate");
        let vitals = &desk.google.reporting;
        vitals.set_crash_rate(&desk.package, 42, "2026-12-20", 0.011);
        vitals.set_crash_rate(&desk.package, 42, "2026-12-21", 0.012);
        vitals.set_crash_rate(&desk.package, 41, "2026-12-21", 0.5);
        let token = desk.reporting_token().await;
        let rate = oore_google_play::crash_rate(&desk.http, &token, &desk.package, 42)
            .await
            .unwrap();
        assert_eq!(rate, Some(0.012));
    });
}

#[test]
fn a_version_without_vitals_has_no_crash_rate() {
    run(async {
        let desk = Desk::new("no_crash_rate");
        let token = desk.reporting_token().await;
        let none = oore_google_play::crash_rate(&desk.http, &token, &desk.package, 42).await;
        assert_eq!(none.unwrap(), None);
        // Vitals need a token of the reporting scope.
        let publisher = oore_google_play::access_token(&desk.http, &desk.key)
            .await
            .unwrap();
        let refused = oore_google_play::crash_rate(&desk.http, &publisher, &desk.package, 42).await;
        assert_eq!(status_of(&refused.unwrap_err()), 403);
    });
}

#[test]
fn app_vitals_come_by_day_and_by_version() {
    run(async {
        let desk = Desk::new("vitals");
        let vitals = &desk.google.reporting;
        for (day, rate, rolling, users) in [
            ("2026-12-20", "0.011", "0.0105", "1200"),
            ("2026-12-21", "0.013", "0.0108", "1300"),
        ] {
            vitals.set_row(
                &desk.package,
                MetricSet::CrashRate,
                day,
                &[],
                &[
                    ("userPerceivedCrashRate", rate),
                    ("userPerceivedCrashRate28dUserWeighted", rolling),
                    ("distinctUsers", users),
                ],
            );
        }
        for (code, rate, users) in [("41", "0.02", "300"), ("42", "0.009", "1000")] {
            vitals.set_row(
                &desk.package,
                MetricSet::CrashRate,
                "2026-12-21",
                &[("versionCode", code)],
                &[
                    ("userPerceivedCrashRate7dUserWeighted", rate),
                    ("distinctUsers", users),
                ],
            );
        }
        let token = desk.reporting_token().await;
        let pace = pace();

        let days = oore_google_play::app_vitals_rate(
            &desk.http,
            &pace,
            &token,
            &desk.package,
            PlayVitalsKind::CrashRate,
        )
        .await
        .unwrap();
        let read: Vec<_> = days
            .iter()
            .map(|day| (day.date.as_str(), day.rate, day.rate_28d, day.users))
            .collect();
        assert_eq!(
            read,
            [
                ("2026-12-20", Some(0.011), Some(0.0105), Some(1200)),
                ("2026-12-21", Some(0.013), Some(0.0108), Some(1300)),
            ]
        );

        let versions = oore_google_play::version_vitals_rates(
            &desk.http,
            &pace,
            &token,
            &desk.package,
            PlayVitalsKind::CrashRate,
            "2026-12-21",
        )
        .await
        .unwrap();
        let read: Vec<(i64, Option<f64>, Option<i64>)> = versions
            .iter()
            .map(|version| (version.version_code, version.rate_7d, version.users))
            .collect();
        assert_eq!(
            read,
            [(41, Some(0.02), Some(300)), (42, Some(0.009), Some(1000))]
        );

        // An app without ANR data has no days.
        let none = oore_google_play::app_vitals_rate(
            &desk.http,
            &pace,
            &token,
            &desk.package,
            PlayVitalsKind::AnrRate,
        )
        .await
        .unwrap();
        assert!(none.is_empty());
    });
}

#[test]
fn the_top_issues_are_the_user_perceived_crashes_and_anrs_by_users() {
    run(async {
        let desk = Desk::new("issues");
        let vitals = &desk.google.reporting;
        let now = desk.google.served.shared.clock.now_utc();
        let hours_ago = |hours: i64| now - chrono::Duration::hours(hours);
        for issue in [
            Issue {
                reports: 90,
                users: 40,
                version_codes: vec![41, 42],
                ..Issue::crash("crash", hours_ago(30))
            },
            Issue {
                kind: IssueKind::Anr,
                cause: "Input dispatching timed out".to_string(),
                users: 60,
                ..Issue::crash("anr", hours_ago(24 * 20))
            },
            Issue {
                kind: IssueKind::NonFatal,
                users: 500,
                ..Issue::crash("non-fatal", hours_ago(30))
            },
            Issue {
                user_perceived: false,
                users: 400,
                ..Issue::crash("background", hours_ago(30))
            },
            Issue {
                users: 300,
                ..Issue::crash("too-old", hours_ago(24 * 40))
            },
        ] {
            vitals.add_issue(&desk.package, issue);
        }
        let token = desk.reporting_token().await;
        let issues =
            oore_google_play::top_error_issues(&desk.http, &pace(), &token, &desk.package, 10)
                .await
                .unwrap();
        let read: Vec<(&str, i64, i64)> = issues
            .iter()
            .map(|issue| (issue.kind.as_str(), issue.users, issue.reports))
            .collect();
        assert_eq!(
            read,
            [("APPLICATION_NOT_RESPONDING", 60, 1), ("CRASH", 40, 90)]
        );
        assert_eq!(issues[0].cause, "Input dispatching timed out");
        assert_eq!(
            (issues[1].first_version_code, issues[1].last_version_code),
            (Some(41), Some(42))
        );
        assert!(issues[1].last_report_time.is_some());
        assert!(issues[1].url.is_some());
    });
}
