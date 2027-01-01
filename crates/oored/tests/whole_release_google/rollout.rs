//! A staged rollout on the production track after its upload: what Oore
//! shows, what each button does at Google Play, and what happens when Play
//! Console, the quota, a token or the network gets in the way.

use oore_fakes::Fault;
use oore_fakes::google::Google;
use oore_fakes::google::play::{Release, Status};
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::common::{
    GoogleApi, PACKAGE, SERVICE_ACCOUNT, Setup, VERSION_CODE, google_knows_the_app, nothing,
    oore_with_a_release_pipeline,
};

const TRACK_PATH: &str = "/androidpublisher/v3/applications/*/edits/*/tracks/*";
const COMMIT_PATH: &str = "/androidpublisher/v3/applications/*/edits/*:commit";

/// An app whose build went to 10% of the production track, and the release
/// Oore recorded for it.
async fn a_release_at_ten_percent(google: &Google) -> (Setup, String) {
    google_knows_the_app(google);
    let setup = oore_with_a_release_pipeline(google, "track: production, rollout: 0.1").await;
    let (_build, release) = setup.release().await;
    assert_eq!(release["state"], "rolling", "{release}");
    assert_eq!(release["rollout_fraction"], 0.1, "{release}");
    let id = release["id"].as_str().expect("a release id").to_string();
    (setup, id)
}

/// The one release on the production track at Google, as `(status, fraction)`.
fn production(google: &Google) -> (Status, Option<f64>) {
    let track = google.play.track(PACKAGE, "production");
    assert_eq!(track.len(), 1, "{track:?}");
    assert_eq!(track[0].version_codes, [VERSION_CODE]);
    (track[0].status, track[0].user_fraction)
}

/// What Oore says about a release, as `(state, fraction)`.
fn shown(release: &Value) -> (&str, f64) {
    (
        release["state"].as_str().unwrap_or_default(),
        release["rollout_fraction"].as_f64().unwrap_or(-1.0),
    )
}

fn commits(google: &Google) -> usize {
    google.play.committed_edits(PACKAGE).len()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_staged_rollout_is_raised_halted_resumed_and_completed_on_the_production_track() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;

    // What the upload left: Oore shows the rollout Google holds.
    assert_eq!(production(&google), (Status::InProgress, Some(0.1)));
    let release = owner.release(&id).await;
    assert_eq!(release["track"], "production");
    assert_eq!(release["version_code"], VERSION_CODE);
    assert_eq!(release["origin"], "oore");
    assert_eq!(commits(&google), 1);

    // "Update rollout" to 25%.
    let raised = owner
        .act_ok(&id, "raise", json!({ "fraction": 0.25 }))
        .await;
    assert_eq!(shown(&raised), ("rolling", 0.25));
    assert_eq!(production(&google), (Status::InProgress, Some(0.25)));

    let halted = owner
        .act_ok(&id, "halt", json!({ "reason": "crashes on start" }))
        .await;
    assert_eq!(shown(&halted), ("halted", 0.25));
    assert_eq!(production(&google), (Status::Halted, Some(0.25)));

    let resumed = owner.act_ok(&id, "resume", nothing()).await;
    assert_eq!(shown(&resumed), ("rolling", 0.25));
    assert_eq!(production(&google), (Status::InProgress, Some(0.25)));

    let completed = owner.act_ok(&id, "complete", nothing()).await;
    assert_eq!(shown(&completed), ("complete", 1.0));
    assert_eq!(production(&google), (Status::Completed, None));

    // One commit for the upload and one for each change, all by the app's
    // account, and no edit left open.
    let committed = google.play.committed_edits(PACKAGE);
    assert_eq!(committed.len(), 5, "{committed:?}");
    assert!(committed.iter().all(|commit| commit.by == SERVICE_ACCOUNT));
    assert!(google.play.open_edits(PACKAGE).is_empty());
    let history = owner.history(&id).await;
    let states: Vec<&str> = history.iter().map(|(state, _)| state.as_str()).collect();
    assert_eq!(
        states,
        ["rolling", "rolling", "halted", "rolling", "complete"]
    );
    assert_eq!(history[2].1, "crashes on start");
    // A finished release has no buttons left.
    let (status, refused) = owner.act(&id, "halt", nothing()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(commits(&google), 5);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_frozen_rollout_reaches_nobody_new_and_can_still_be_halted() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    let freeze = json!({ "project_id": setup.app.id, "reason": "Holidays" });
    let frozen = |status: StatusCode, answer: &Value| {
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["code"], "release_frozen", "{answer}");
    };
    let (status, answer) = owner
        .send(Method::PUT, "/v1/release-freezes", Some(&freeze))
        .await;
    assert!(status.is_success(), "{answer}");

    for (action, body) in [
        ("raise", json!({ "fraction": 0.5 })),
        ("complete", nothing()),
    ] {
        let (status, answer) = owner.act(&id, action, body).await;
        frozen(status, &answer);
    }
    assert_eq!(production(&google), (Status::InProgress, Some(0.1)));

    let halted = owner.act_ok(&id, "halt", nothing()).await;
    assert_eq!(shown(&halted), ("halted", 0.1));
    let (status, answer) = owner.act(&id, "resume", nothing()).await;
    frozen(status, &answer);
    assert_eq!(production(&google), (Status::Halted, Some(0.1)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_halt_in_play_console_is_noticed_before_oore_raises_the_rollout() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    // Someone halts the rollout in Play Console.
    google.play.console_release(
        PACKAGE,
        "production",
        Release {
            status: Status::Halted,
            ..Release::staged(VERSION_CODE, 0.1)
        },
    );

    let (status, refused) = owner.act(&id, "raise", json!({ "fraction": 0.5 })).await;

    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "invalid_release_state");
    assert_eq!(
        refused["error"],
        "Cannot raise this release: Play Console shows it as halted now"
    );
    // The halt stands at Google, and Oore now shows it.
    assert_eq!(production(&google), (Status::Halted, Some(0.1)));
    assert_eq!(commits(&google), 1, "Oore committed nothing");
    assert!(google.play.open_edits(PACKAGE).is_empty());
    let release = owner.release(&id).await;
    assert_eq!(shown(&release), ("halted", 0.1));
    let history = owner.history(&id).await;
    assert_eq!(
        history
            .last()
            .map(|(state, reason)| (state.as_str(), reason.as_str())),
        Some(("halted", "Halted in Play Console"))
    );
    // Resuming is a decision someone takes knowing about the halt.
    let resumed = owner.act_ok(&id, "resume", nothing()).await;
    assert_eq!(shown(&resumed), ("rolling", 0.1));
    assert_eq!(production(&google), (Status::InProgress, Some(0.1)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_raised_in_play_console_is_halted_where_play_has_it() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    // Someone raises the rollout to 50% in Play Console.
    google
        .play
        .console_release(PACKAGE, "production", Release::staged(VERSION_CODE, 0.5));

    let halted = owner.act_ok(&id, "halt", nothing()).await;

    // Oore halts the rollout Google has, not the 10% it last saw.
    assert_eq!(shown(&halted), ("halted", 0.5));
    assert_eq!(production(&google), (Status::Halted, Some(0.5)));
    let history = owner.history(&id).await;
    assert!(
        history.iter().any(
            |(state, reason)| state == "rolling" && reason == "Rollout changed in Play Console"
        ),
        "{history:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_made_in_play_console_is_adopted_once_and_can_be_finished_from_oore() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    // Someone stages another version on the open testing track in Play Console.
    google
        .play
        .console_release(PACKAGE, "beta", Release::staged(77, 0.3));
    let sync = json!({ "project_id": setup.app.id });

    let first = owner.post("/v1/releases/store-sync", sync.clone()).await;
    let second = owner.post("/v1/releases/store-sync", sync).await;

    assert_eq!(first["apps"], 1, "{first}");
    assert_eq!(first["adopted"], 1, "{first}");
    assert_eq!(first["errors"], json!([]), "{first}");
    assert_eq!(second["adopted"], 0, "{second}");
    let listed = owner
        .get(&format!("/v1/releases?project_id={}", setup.app.id))
        .await;
    let releases = listed["releases"].as_array().expect("releases");
    assert_eq!(releases.len(), 2, "{listed}");
    let adopted = releases
        .iter()
        .find(|release| release["origin"] == "adopted")
        .unwrap_or_else(|| panic!("no adopted release in {listed}"));
    assert_eq!(adopted["track"], "beta");
    assert_eq!(adopted["version_code"], 77);
    assert_eq!(shown(adopted), ("rolling", 0.3));
    assert_eq!(adopted["state_reason"], "Found rolling out in Play Console");
    // Oore does not drive a rollout it did not start.
    assert_eq!(adopted["auto_rollout"], false);
    assert!(adopted.get("build_id").is_none(), "{adopted}");
    // The reads left nothing behind at Google, and Oore's own release is as it was.
    assert!(google.play.open_edits(PACKAGE).is_empty());
    assert_eq!(commits(&google), 1);
    assert_eq!(shown(&owner.release(&id).await), ("rolling", 0.1));

    let adopted_id = adopted["id"].as_str().expect("a release id");
    let completed = owner.act_ok(adopted_id, "complete", nothing()).await;

    assert_eq!(shown(&completed), ("complete", 1.0));
    let beta = google.play.track(PACKAGE, "beta");
    assert_eq!(beta.len(), 1, "{beta:?}");
    assert_eq!(beta[0].version_codes, [77]);
    assert_eq!(beta[0].status, Status::Completed);
    // The production rollout was not touched by the change to the other track.
    assert_eq!(production(&google), (Status::InProgress, Some(0.1)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_refusal_in_the_middle_of_a_change_is_waited_out_and_the_change_made_once() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    // Google's quota runs out for one call.
    google.play.exhaust_quota(1);

    let raised = setup
        .owner
        .act_ok(&id, "raise", json!({ "fraction": 0.25 }))
        .await;

    assert_eq!(shown(&raised), ("rolling", 0.25));
    assert_eq!(production(&google), (Status::InProgress, Some(0.25)));
    assert_eq!(commits(&google), 2);
    let refused: Vec<_> = google
        .served
        .shared
        .requests
        .all()
        .into_iter()
        .filter(|asked| asked.status == 429)
        .collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(google.play.open_edits(PACKAGE).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_refusal_that_asks_for_a_long_wait_fails_the_change_and_leaves_play_as_it_was() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    // The edit is open when Google asks for a wait longer than Oore waits.
    google.served.shared.requests.clear();
    google.served.shared.faults.plant(
        Fault::on("PUT", TRACK_PATH)
            .reply(
                429,
                r#"{"error":{"code":429,"message":"Quota exceeded for quota metric 'Queries'","status":"RESOURCE_EXHAUSTED"}}"#,
            )
            .header("Retry-After", "30")
            .once(),
    );

    let (status, refused) = owner.act(&id, "raise", json!({ "fraction": 0.25 })).await;

    assert_eq!(status, StatusCode::BAD_GATEWAY, "{refused}");
    let message = refused["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("429") && message.contains("Quota exceeded"),
        "the person reads Google's reason: {refused}"
    );
    // Nothing changed on either side, and the edit was discarded.
    assert_eq!(production(&google), (Status::InProgress, Some(0.1)));
    assert_eq!(commits(&google), 1);
    assert!(google.play.open_edits(PACKAGE).is_empty());
    assert_eq!(shown(&owner.release(&id).await), ("rolling", 0.1));
    assert_eq!(
        google.served.shared.requests.count("PUT", TRACK_PATH),
        1,
        "Oore did not ask again against Google's wish"
    );

    // Pressing the button again later works.
    let raised = owner
        .act_ok(&id, "raise", json!({ "fraction": 0.25 }))
        .await;
    assert_eq!(shown(&raised), ("rolling", 0.25));
    assert_eq!(production(&google), (Status::InProgress, Some(0.25)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tokens_that_expired_between_two_changes_are_replaced_and_the_work_carries_on() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    let sync = json!({ "project_id": setup.app.id });
    owner
        .act_ok(&id, "raise", json!({ "fraction": 0.25 }))
        .await;
    let read = owner.post("/v1/releases/store-sync", sync.clone()).await;
    assert_eq!(read["errors"], json!([]), "{read}");
    let issued = google.accounts.tokens_issued();

    // Every token Google issued is no longer good.
    google.accounts.expire_tokens();
    google
        .play
        .console_release(PACKAGE, "beta", Release::staged(77, 0.3));
    let halted = owner.act_ok(&id, "halt", nothing()).await;
    let read = owner.post("/v1/releases/store-sync", sync).await;

    assert_eq!(shown(&halted), ("halted", 0.25));
    assert_eq!(production(&google), (Status::Halted, Some(0.25)));
    assert_eq!(read["errors"], json!([]), "{read}");
    assert_eq!(read["adopted"], 1, "{read}");
    assert!(
        google.accounts.tokens_issued() > issued,
        "Oore asked Google for new tokens"
    );
    // The store sync keeps its token between reads: Google turned the old
    // one down once, and the read was made again with a new one.
    let turned_down = google
        .served
        .shared
        .requests
        .all()
        .iter()
        .filter(|asked| asked.status == 401)
        .count();
    assert_eq!(turned_down, 1);
    assert!(google.play.open_edits(PACKAGE).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_lost_on_the_track_update_is_asked_again_and_the_change_committed_once() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    // Google takes the new rollout into the edit, and the answer never arrives.
    google.served.shared.requests.clear();
    google
        .served
        .shared
        .faults
        .plant(Fault::on("PUT", TRACK_PATH).lose_reply().once());

    let raised = setup
        .owner
        .act_ok(&id, "raise", json!({ "fraction": 0.25 }))
        .await;

    assert_eq!(shown(&raised), ("rolling", 0.25));
    assert_eq!(production(&google), (Status::InProgress, Some(0.25)));
    assert_eq!(
        commits(&google),
        2,
        "the upload's commit and one for the change"
    );
    assert_eq!(
        google.served.shared.requests.count("PUT", TRACK_PATH),
        2,
        "the update Google did not answer, and the same update again"
    );
    assert!(google.play.open_edits(PACKAGE).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_whose_commit_answer_is_lost_is_shown_as_made_and_not_made_twice() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    // Google commits the new rollout, and the answer never arrives.
    google.served.shared.requests.clear();
    google
        .served
        .shared
        .faults
        .plant(Fault::on("POST", COMMIT_PATH).lose_reply().once());

    let raised = owner
        .act_ok(&id, "raise", json!({ "fraction": 0.25 }))
        .await;

    // Oore read the track, saw the change there, and says so.
    assert_eq!(shown(&raised), ("rolling", 0.25));
    assert_eq!(production(&google), (Status::InProgress, Some(0.25)));
    assert_eq!(shown(&owner.release(&id).await), ("rolling", 0.25));
    assert_eq!(commits(&google), 2, "the upload's commit and the change's");
    assert_eq!(
        google.served.shared.requests.count("POST", COMMIT_PATH),
        1,
        "the commit was not sent again"
    );
    assert!(google.play.open_edits(PACKAGE).is_empty());
    let history = owner.history(&id).await;
    let states: Vec<&str> = history.iter().map(|(state, _)| state.as_str()).collect();
    assert_eq!(states, ["rolling", "rolling"], "{history:?}");

    // Pressing the button again for the same percentage changes nothing.
    let (status, refused) = owner.act(&id, "raise", json!({ "fraction": 0.25 })).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{refused}");
    assert_eq!(production(&google), (Status::InProgress, Some(0.25)));
    assert_eq!(commits(&google), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_commit_answer_oore_cannot_look_into_is_an_error_and_a_check_shows_the_change() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    // Google commits the new rollout and the answer never arrives; when
    // Oore then reads the track (its third read: one before the change, one
    // for it), Google refuses.
    google.served.shared.requests.clear();
    let faults = &google.served.shared.faults;
    faults.plant(Fault::on("POST", COMMIT_PATH).lose_reply().once());
    faults.plant(Fault::on("GET", TRACK_PATH).times(2));
    faults.plant(
        Fault::on("GET", TRACK_PATH)
            .reply(
                403,
                r#"{"error":{"code":403,"message":"The caller does not have permission","status":"PERMISSION_DENIED"}}"#,
            )
            .once(),
    );

    let (status, refused) = owner.act(&id, "raise", json!({ "fraction": 0.25 })).await;

    // Oore does not know, says so, and neither claims nor repeats the change.
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{refused}");
    let message = refused["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("answer to the commit was lost")
            && message.contains("check the store again"),
        "{refused}"
    );
    assert_eq!(google.served.shared.requests.count("POST", COMMIT_PATH), 1);
    assert_eq!(google.served.shared.requests.count("GET", TRACK_PATH), 3);
    assert_eq!(shown(&owner.release(&id).await), ("rolling", 0.1));
    assert_eq!(production(&google), (Status::InProgress, Some(0.25)));

    // "Check the store again now" shows what Google has.
    let checked = owner.act_ok(&id, "retry", nothing()).await;

    assert_eq!(shown(&checked), ("rolling", 0.25));
    assert_eq!(commits(&google), 2);
    assert!(google.play.open_edits(PACKAGE).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_play_holds_for_manual_review_is_recorded_as_blocked_until_someone_says_it_was_sent()
 {
    let google = Google::start().await;
    google_knows_the_app(&google);
    // Play cannot send this app's changes for review by itself.
    google.play.require_manual_review(PACKAGE, true);
    let setup = oore_with_a_release_pipeline(&google, "track: production, rollout: 0.1").await;
    let owner = &setup.owner;

    let (build, release) = setup.release().await;

    // Google took the commit only with `changesNotSentForReview=true`.
    let committed = google.play.committed_edits(PACKAGE);
    assert_eq!(committed.len(), 1, "{committed:?}");
    assert!(!committed[0].sent_for_review);
    assert_eq!(
        google.served.shared.requests.count("POST", COMMIT_PATH),
        2,
        "one refused commit, one that holds the change"
    );
    // Oore does not call it a rollout: nothing reaches users yet.
    assert_eq!(shown(&release), ("blocked", 0.1));
    let reason = release["state_reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("Play Console holds the change") && reason.contains("Send for review"),
        "{release}"
    );
    let actions = release["allowed_actions"].as_array().expect("actions");
    assert!(
        actions.contains(&json!("mark_sent_for_review")),
        "{release}"
    );
    assert!(!actions.contains(&json!("raise")), "{release}");
    let log = owner.build_log(&build.id).await;
    assert!(
        log.iter().any(|line| line.contains("Send for review")),
        "the build log says what is left to do: {log:#?}"
    );
    let (status, refused) = owner
        .act(
            release["id"].as_str().unwrap(),
            "raise",
            json!({ "fraction": 0.5 }),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");

    // Someone presses "Send for review" in Play Console and says so in Oore.
    let id = release["id"].as_str().expect("a release id");
    let sent = owner.act_ok(id, "mark_sent_for_review", nothing()).await;

    assert_eq!(shown(&sent), ("rolling", 0.1));
    assert_eq!(commits(&google), 1, "marking it tells Google nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_promotion_play_holds_for_manual_review_is_blocked_until_someone_says_it_was_sent() {
    let google = Google::start().await;
    google_knows_the_app(&google);
    let setup = oore_with_a_release_pipeline(&google, "track: internal").await;
    let owner = &setup.owner;
    let (build, _) = setup.release().await;
    let environments = format!("/v1/projects/{}/environments", setup.app.id);
    let environment = owner
        .post(
            &environments,
            json!({
                "key": "prod",
                "name": "Production",
                "store": "google_play",
                "track": "production",
            }),
        )
        .await;
    google.play.require_manual_review(PACKAGE, true);

    owner
        .post(
            &format!("/v1/projects/{}/promotions", setup.app.id),
            json!({ "build_id": build.id, "environment_id": environment["id"] }),
        )
        .await;

    let releases = owner.releases_of_build(&build.id).await;
    let promoted = releases
        .iter()
        .find(|release| release["track"] == "production")
        .expect("a release on production");
    assert_eq!(promoted["state"], "blocked", "{promoted}");
    let sent = owner
        .act_ok(
            promoted["id"].as_str().expect("a release id"),
            "mark_sent_for_review",
            nothing(),
        )
        .await;
    assert_eq!(sent["state"], "rolling", "{sent}");
    assert_eq!(
        commits(&google),
        2,
        "the upload and the promotion, once each"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rollout_change_play_holds_for_manual_review_is_blocked_until_someone_says_it_was_sent() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    // From now on Play cannot send this app's changes for review by itself.
    google.play.require_manual_review(PACKAGE, true);

    let held = owner
        .act_ok(&id, "raise", json!({ "fraction": 0.25 }))
        .await;

    let committed = google.play.committed_edits(PACKAGE);
    assert_eq!(committed.len(), 2, "{committed:?}");
    assert!(!committed[1].sent_for_review, "Play holds the change");
    // Oore does not say the rollout reached 25% of users: nothing was sent.
    assert_eq!(shown(&held), ("blocked", 0.25));
    let reason = held["state_reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("Play Console holds this rollout change")
            && reason.contains("Send for review"),
        "{held}"
    );
    let actions = held["allowed_actions"].as_array().expect("actions");
    assert!(actions.contains(&json!("mark_sent_for_review")), "{held}");
    assert!(!actions.contains(&json!("raise")), "{held}");
    assert_eq!(shown(&owner.release(&id).await), ("blocked", 0.25));
    // Nothing more goes to Google while the change waits.
    let (status, refused) = owner.act(&id, "raise", json!({ "fraction": 0.5 })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(commits(&google), 2);

    // Someone presses "Send for review" in Play Console and says so in Oore.
    let sent = owner.act_ok(&id, "mark_sent_for_review", nothing()).await;

    assert_eq!(shown(&sent), ("rolling", 0.25));
    assert_eq!(commits(&google), 2, "marking it tells Google nothing");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_rollout_change_google_rejects_leaves_the_release_where_users_have_it() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    google.play.require_manual_review(PACKAGE, true);
    owner
        .act_ok(&id, "raise", json!({ "fraction": 0.25 }))
        .await;

    let rejected = owner.act_ok(&id, "mark_rejected", nothing()).await;

    assert_eq!(shown(&rejected), ("rolling", 0.1));
    assert_eq!(rejected["auto_rollout"], false, "{rejected}");
    assert_eq!(commits(&google), 2, "marking it tells Google nothing");
    let actions = rejected["allowed_actions"].as_array().expect("actions");
    assert!(actions.contains(&json!("halt")), "{rejected}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_halt_play_holds_for_manual_review_still_stops_oore_from_driving_the_rollout() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    google.play.require_manual_review(PACKAGE, true);

    let halted = setup.owner.act_ok(&id, "halt", nothing()).await;

    assert_eq!(shown(&halted), ("halted", 0.1));
    assert_eq!(production(&google), (Status::Halted, Some(0.1)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_change_made_in_play_console_shows_after_a_check_now_and_nothing_is_sent_to_google() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    let owner = &setup.owner;
    let release = owner.release(&id).await;
    let actions = release["allowed_actions"].as_array().expect("actions");
    assert!(actions.contains(&json!("retry")), "{release}");
    // Someone raises the rollout to 50% in Play Console.
    google
        .play
        .console_release(PACKAGE, "production", Release::staged(VERSION_CODE, 0.5));
    assert_eq!(shown(&owner.release(&id).await), ("rolling", 0.1));

    let checked = owner.act_ok(&id, "retry", nothing()).await;

    assert_eq!(shown(&checked), ("rolling", 0.5));
    assert_eq!(
        owner
            .history(&id)
            .await
            .last()
            .map(|(_, reason)| reason.as_str()),
        Some("Rollout changed in Play Console")
    );
    assert_eq!(commits(&google), 1, "a check commits nothing");
    assert!(google.play.open_edits(PACKAGE).is_empty());

    // Someone halts it there, then completes it; each check shows it.
    google.play.console_release(
        PACKAGE,
        "production",
        Release {
            status: Status::Halted,
            ..Release::staged(VERSION_CODE, 0.5)
        },
    );
    let checked = owner.act_ok(&id, "retry", nothing()).await;
    assert_eq!(shown(&checked), ("halted", 0.5));
    google.play.console_release(
        PACKAGE,
        "production",
        Release::new(Status::Completed, &[VERSION_CODE]),
    );
    let checked = owner.act_ok(&id, "retry", nothing()).await;
    assert_eq!(shown(&checked), ("complete", 1.0));
    assert_eq!(commits(&google), 1);
    // A finished release is not checked any more.
    let (status, refused) = owner.act(&id, "retry", nothing()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quota_refusal_on_a_release_action_says_the_same_request_may_work_later() {
    let google = Google::start().await;
    let (setup, id) = a_release_at_ten_percent(&google).await;
    google.served.shared.faults.plant(
        Fault::on("PUT", TRACK_PATH)
            .reply(
                429,
                r#"{"error":{"code":429,"message":"Quota exceeded for quota metric 'Queries'","status":"RESOURCE_EXHAUSTED"}}"#,
            )
            .header("Retry-After", "30")
            .once(),
    );

    let (status, refused) = setup
        .owner
        .act(&id, "raise", json!({ "fraction": 0.25 }))
        .await;

    assert_eq!(status, StatusCode::BAD_GATEWAY, "{refused}");
    assert_eq!(refused["code"], "store_rejected");
    assert_eq!(refused["retryable"], true, "{refused}");
    // A refusal that waiting does not cure stays as it was.
    google.play.revoke(SERVICE_ACCOUNT, PACKAGE);
    let (_status, refused) = setup
        .owner
        .act(&id, "raise", json!({ "fraction": 0.25 }))
        .await;
    assert_eq!(refused["retryable"], false, "{refused}");
}
