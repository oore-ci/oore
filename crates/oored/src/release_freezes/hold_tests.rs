//! What a freeze holds, asked for the way people and runners ask.

use serde_json::{Value, json};

use crate::artifacts::upload_tests::{World, world};

const FREEZES: &str = "/v1/release-freezes";

impl World {
    /// Freezes `p1` and returns the freeze's id.
    async fn freeze(&self) -> String {
        let freeze = json!({ "project_id": "p1", "reason": "Holidays" });
        let (status, made) = self.send("PUT", &self.owner, FREEZES, freeze).await;
        assert_eq!(status, 200, "{made}");
        made["id"].as_str().unwrap().to_string()
    }

    async fn lift(&self, freeze: &str) {
        let path = format!("{FREEZES}/{freeze}");
        let (status, answer) = self.send("DELETE", &self.owner, &path, json!({})).await;
        assert_eq!(status, 204, "{answer}");
    }

    /// Has the app's pipeline upload to Google Play's internal track.
    async fn publish_to_play(&self) {
        self.exec(
            "INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, created_at, updated_at) \
             VALUES ('t1', 'pl1', 'google_play', 1, \
               '{\"enabled\":true,\"service_account_secret\":\"PLAY\",\"track\":\"internal\"}', 0, 0)",
        )
        .await;
    }
}

fn assert_frozen((status, answer): (u16, Value)) {
    assert_eq!(
        (status, &answer["code"]),
        (409, &json!("release_frozen")),
        "{answer}"
    );
    assert!(answer["error"].as_str().unwrap().contains("Holidays"));
}

#[tokio::test]
async fn a_frozen_app_uploads_no_finished_build_to_a_store() {
    let w = world().await;
    w.publish_to_play().await;
    w.exec(
        "UPDATE builds SET status = 'failed', runner_id = NULL, step_results = \
            '[{\"name\":\"artifacts\",\"status\":\"succeeded\",\"started_at\":0,\"finished_at\":0,\"duration_ms\":0}, \
              {\"name\":\"publish-play\",\"status\":\"failed\",\"started_at\":0,\"finished_at\":0,\"duration_ms\":0}]' \
         WHERE id = 'b1'; \
         INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, created_at) \
         VALUES ('a1', 'b1', 'app-release.aab', 'aab', 'x/app-release.aab', 0)",
    )
    .await;
    let send = async || {
        let to = json!({ "store": "google_play", "track": "internal" });
        w.send("POST", &w.owner, "/v1/builds/b1/send", to).await
    };
    let retry = async || {
        let step = json!({ "step": "publish-play" });
        w.send("POST", &w.owner, "/v1/builds/b1/retry-step", step)
            .await
    };

    let freeze = w.freeze().await;
    assert_frozen(send().await);
    assert_frozen(retry().await);
    assert_eq!(
        w.texts("SELECT id FROM builds ORDER BY id").await,
        ["b1", "b2"]
    );

    w.lift(&freeze).await;
    let (status, answer) = retry().await;
    assert_eq!(status, 201, "{answer}");
}

#[tokio::test]
async fn a_runner_that_reaches_the_upload_during_a_freeze_is_told_to_upload_nothing() {
    let w = world().await;
    w.publish_to_play().await;
    let plan = async || {
        let path = format!("{}/v1/runners/mac/jobs/b1/publish", w.base);
        let request = w.client.get(path).bearer_auth("mac");
        let request = request.header("x-oore-signing-token", "grant-b1");
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 200);
        response.json::<Value>().await.unwrap()
    };
    assert_eq!(plan().await["google_play"]["track"], "internal");

    let freeze = w.freeze().await;
    let held = plan().await;
    assert_eq!(held["google_play"], Value::Null, "{held}");
    assert_eq!(held["frozen"], "Holidays");

    w.lift(&freeze).await;
    let open = plan().await;
    assert_eq!(open["google_play"]["track"], "internal", "{open}");
    assert_eq!(open["frozen"], Value::Null);
}

#[tokio::test]
async fn a_freeze_holds_promotions_and_their_approval_but_not_a_rejection() {
    let w = world().await;
    w.exec(
        "UPDATE builds SET status = 'succeeded', runner_id = NULL WHERE id = 'b1'; \
         INSERT INTO releases (id, project_id, build_id, store, track, package_name, version_code, \
            state, rollout_fraction, created_at, updated_at) \
         VALUES ('r1', 'p1', 'b1', 'google_play', 'internal', 'com.example', 7, 'complete', 1, 0, 0)",
    )
    .await;
    let production = json!({
        "key": "production", "name": "Production", "store": "google_play",
        "track": "production", "approval_required": true,
    });
    let path = "/v1/projects/p1/environments";
    let (status, made) = w.send("POST", &w.owner, path, production).await;
    assert_eq!(status, 200, "{made}");
    let promote = async || {
        let into = json!({ "build_id": "b1", "environment_id": made["id"] });
        w.send("POST", &w.owner, "/v1/projects/p1/promotions", into)
            .await
    };

    let freeze = w.freeze().await;
    assert_frozen(promote().await);
    let promotions = "SELECT state FROM environment_promotions";
    assert!(w.texts(promotions).await.is_empty());
    w.lift(&freeze).await;

    let (status, waiting) = promote().await;
    assert_eq!(status, 200, "{waiting}");
    assert_eq!(waiting["state"], "pending");
    let decide = async |decision: &str| {
        let id = waiting["id"].as_str().unwrap();
        let path = format!("/v1/projects/p1/promotions/{id}/{decision}");
        w.send("POST", &w.owner, &path, json!({})).await
    };
    w.freeze().await;
    assert_frozen(decide("approve").await);
    assert_eq!(w.texts(promotions).await, ["pending"]);
    let (status, answer) = decide("reject").await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(w.texts(promotions).await, ["rejected"]);
}

#[tokio::test]
async fn maintainers_freeze_their_own_app_and_only_admins_every_app() {
    let w = world().await;
    let of = |project: Option<&str>| json!({ "project_id": project, "reason": "Sale" });
    let set = async |who: &str, project: Option<&str>| {
        let token = w.session(who).await;
        w.send("PUT", &token, FREEZES, of(project)).await
    };
    for (who, project, expected) in [
        ("dev", Some("p1"), 403),
        ("other", Some("p1"), 404),
        ("lead", None, 403),
        ("lead", Some("p1"), 200),
        ("owner", None, 200),
    ] {
        let (status, answer) = set(who, project).await;
        assert_eq!(status, expected, "{who} {project:?}: {answer}");
    }

    let frozen = "SELECT scope FROM release_freezes ORDER BY scope";
    let freeze_of = async |scope: &str| -> String {
        sqlx::query_scalar("SELECT id FROM release_freezes WHERE scope = ?1")
            .bind(scope)
            .fetch_one(&w.pool)
            .await
            .unwrap()
    };
    let (app, every) = (freeze_of("p1").await, freeze_of("*").await);
    for (who, freeze, expected) in [
        ("dev", &app, 403),
        ("other", &app, 404),
        ("lead", &every, 403),
    ] {
        let path = format!("{FREEZES}/{freeze}");
        let token = w.session(who).await;
        let (status, answer) = w.send("DELETE", &token, &path, json!({})).await;
        assert_eq!(status, expected, "{who}: {answer}");
    }
    assert_eq!(w.texts(frozen).await, ["*", "p1"]);
    // The maintainer lifts the freeze of their own app.
    let lead = w.session("lead").await;
    let path = format!("{FREEZES}/{app}");
    let (status, answer) = w.send("DELETE", &lead, &path, json!({})).await;
    assert_eq!(status, 204, "{answer}");
    assert_eq!(w.texts(frozen).await, ["*"]);
}
