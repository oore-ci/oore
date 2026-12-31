//! Every change Oore asks of Apple during a release, with the answer lost
//! once: Apple did it, and Oore cannot know. Whichever answer is lost, the
//! release must end as it does without a fault, with nothing done twice.

use futures_util::{StreamExt, stream};
use oore_fakes::Fault;
use oore_fakes::apple::{BetaReview, Processed, Review};
use serde_json::{Value, json};

use crate::asc::AppStoreApi;
use crate::runner::Ipa;
use crate::stage::{BUNDLE_ID, Stage, id, offers};

/// How many releases run at a time.
const AT_ONCE: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Flow {
    /// Submitted, approved and released by hand.
    Manual,
    /// The same, pulled from review and resubmitted on the way.
    Pulled,
    /// Phased, paused, resumed and completed.
    Phased,
    /// To an external TestFlight group.
    External,
}

/// A request by method and path, and how many like it came before.
type Nth = (String, String, u32);

/// Presses a button of a release until it works, as an owner would. Returns
/// how often it failed.
async fn press(stage: &Stage, release: &str, action: &str) -> usize {
    for failed in 0..3 {
        let detail = stage.owner.release(release).await;
        assert!(offers(&detail["release"], action), "{action}: {detail}");
        let (status, _) = stage.owner.try_release_action(release, action).await;
        if status.is_success() {
            return failed;
        }
    }
    panic!("{action} failed three times");
}

/// What a flow left at Apple and in Oore, how many button presses failed,
/// and the changes Oore asked for.
async fn run(flow: Flow, lost: Option<&Nth>) -> (Value, usize, Vec<Nth>) {
    let stage = Stage::start(match flow {
        Flow::Manual | Flow::Pulled => {
            "{ app_store: { submit_for_review: true, release_type: manual } }"
        }
        Flow::Phased => "{ app_store: { submit_for_review: true, phased_release: true } }",
        Flow::External => "{ testflight: { group: Testers } }",
    })
    .await;
    let apple = &stage.apple;
    apple.add_live_version(&stage.apple_app, "1.0.0", "1");
    let mut groups: Option<&[&str]> = None;
    if flow == Flow::External {
        apple.add_beta_group(&stage.apple_app, "Testers", false, false);
        groups = Some(&["Testers"]);
    }
    let runner = stage.runner().await;
    let ipa = Ipa::new(BUNDLE_ID, "1.1.0", "7").with_notes("Faster sync.");
    let (job, uploaded) = stage.upload_attempt(&runner, &ipa).await;
    assert!(uploaded.succeeded());
    let build = stage.build_at_apple(&ipa);
    apple.finish_processing(&build, Processed::Valid);
    apple.served.shared.requests.clear();
    if let Some((method, path, before)) = lost {
        let fault = Fault::on(method, path).lose_reply().after(*before).once();
        apple.served.shared.faults.plant(fault);
    }
    runner.report_upload(&job, &ipa, groups).await;
    runner.finish(&job).await;

    let release = id(&stage.owner.releases_of_build(&job.build_id).await[0]).to_string();
    let reaches = async |state: &str| {
        let there = |release: &Value| release["state"] == state;
        stage.follow(&release, state, there).await;
    };
    let mut failed = 0;
    reaches("in_review").await;
    if flow == Flow::Pulled {
        failed += press(&stage, &release, "pull_from_review").await;
        reaches("rejected").await;
        failed += press(&stage, &release, "resubmit").await;
        reaches("in_review").await;
    }
    if flow == Flow::External {
        apple.beta_review(&build, BetaReview::Approve);
    } else {
        for submission in apple.submissions(&stage.apple_app) {
            if submission["attributes"]["state"] == "WAITING_FOR_REVIEW" {
                apple.review(id(&submission), Review::Approve);
            }
        }
    }
    match flow {
        Flow::Manual | Flow::Pulled => {
            reaches("approved").await;
            failed += press(&stage, &release, "release_now").await;
        }
        Flow::Phased => {
            reaches("rolling").await;
            failed += press(&stage, &release, "pause").await;
            failed += press(&stage, &release, "resume").await;
            failed += press(&stage, &release, "complete").await;
        }
        Flow::External => {}
    }
    reaches("complete").await;

    let detail = stage.owner.release(&release).await;
    let history: Vec<Value> = detail["history"]
        .as_array()
        .expect("a history")
        .iter()
        .map(|entry| json!([entry["to_state"], entry["reason"]]))
        .collect();
    let at_apple: Vec<Value> = [
        "appStoreVersions",
        "appStoreVersionLocalizations",
        "appStoreVersionPhasedReleases",
        "appStoreVersionReleaseRequests",
        "reviewSubmissions",
        "reviewSubmissionItems",
        "betaBuildLocalizations",
        "betaAppReviewSubmissions",
    ]
    .into_iter()
    .map(|kind| {
        let states: Vec<Value> = apple
            .resources(kind)
            .iter()
            .map(|resource| {
                let attributes = &resource["attributes"];
                json!([
                    attributes["state"],
                    attributes["appVersionState"],
                    attributes["phasedReleaseState"],
                    attributes["betaReviewState"],
                    attributes["releaseType"],
                    attributes["whatsNew"],
                ])
            })
            .collect();
        json!([kind, states])
    })
    .collect();
    let left = json!({
        "status": detail["release"]["store_status"],
        "error": detail["release"]["store_error"],
        "history": history,
        "at_apple": at_apple,
    });

    let mut changes: Vec<Nth> = Vec::new();
    for asked in apple.served.shared.requests.all() {
        if asked.method == "GET" {
            continue;
        }
        // `/v1/{kind}/{id}/…`
        let path = asked
            .path
            .split('/')
            .enumerate()
            .map(|(place, part)| if place == 3 { "*" } else { part })
            .collect::<Vec<_>>()
            .join("/");
        let before = changes
            .iter()
            .filter(|(method, other, _)| *method == asked.method && *other == path)
            .count();
        changes.push((asked.method, path, before as u32));
    }
    (left, failed, changes)
}

async fn every_answer_may_be_lost(flow: Flow) {
    let (expected, failed, changes) = run(flow, None).await;
    assert_eq!(failed, 0);
    assert!(changes.len() >= 4, "{changes:?}");
    let expected = &expected;
    stream::iter(&changes)
        .for_each_concurrent(AT_ONCE, async |lost| {
            let (left, failed, _) = run(flow, Some(lost)).await;
            assert_eq!(left, *expected, "{flow:?}, lost: {lost:?}");
            // Only the last request of "resubmit" submits; the ones before
            // it have to be asked again.
            let half_way = flow == Flow::Pulled && lost.0 == "POST" && lost.2 == 1;
            assert_eq!(failed, usize::from(half_way), "{flow:?}, lost: {lost:?}");
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manual_release_survives_every_lost_answer() {
    every_answer_may_be_lost(Flow::Manual).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_resubmitted_release_survives_every_lost_answer() {
    every_answer_may_be_lost(Flow::Pulled).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_phased_release_survives_every_lost_answer() {
    every_answer_may_be_lost(Flow::Phased).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_beta_release_survives_every_lost_answer() {
    every_answer_may_be_lost(Flow::External).await;
}
