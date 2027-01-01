//! What goes with a deleted app or pipeline, and what must stay.

use serde_json::{Value, json};

use crate::artifacts::upload_tests::{World, world};

impl World {
    /// Gives a running build a log line and a file, and ends it.
    async fn finish_with_output(&self, runner: &str, build: &str, name: &str) {
        let line = json!({ "sequence": 1, "content": name, "stream": "stdout" });
        let path = format!("/v1/runners/{runner}/jobs/{build}/logs");
        let (status, answer) = self
            .send("POST", runner, &path, json!({ "chunks": [line] }))
            .await;
        assert_eq!(status, 200, "{answer}");
        self.add_file(runner, build, name, "an app").await;
        self.finish_build(runner, build, "succeeded").await;
    }

    async fn delete(&self, who: &str, path: &str) -> (u16, Value) {
        let token = self.session(who).await;
        self.request("DELETE", Some(&token), path, None).await
    }

    /// Everything kept about the builds, one line each.
    async fn kept(&self) -> Vec<String> {
        self.texts(
            "SELECT 'app ' || id FROM projects \
             UNION ALL SELECT 'pipeline ' || id FROM pipelines \
             UNION ALL SELECT 'build ' || id FROM builds \
             UNION ALL SELECT 'log ' || content FROM build_logs \
             UNION ALL SELECT 'file ' || name FROM artifacts \
             UNION ALL SELECT 'release ' || id FROM releases \
             UNION ALL SELECT 'secret ' || id FROM secrets \
             UNION ALL SELECT 'member ' || user_id FROM project_members ORDER BY 1",
        )
        .await
    }
}

const RELEASES: &str = "INSERT INTO releases (id, project_id, build_id, store, track, state, created_at, updated_at) \
     VALUES ('r1', 'p1', 'b1', 'google_play', 'production', 'complete', 0, 0), \
            ('r2', 'p2', 'b2', 'google_play', 'production', 'rolling', 0, 0)";

#[tokio::test]
async fn a_deleted_app_takes_its_builds_files_and_logs_and_nothing_of_another_app() {
    let w = world().await;
    w.finish_with_output("mac", "b1", "kite.apk").await;
    w.finish_with_output("mini", "b2", "coin.apk").await;
    w.exec(RELEASES).await;
    for (place, value) in [
        ("/v1/projects/p1/secrets", "kite"),
        ("/v1/projects/p2/secrets", "coin"),
    ] {
        let secret = json!({ "name": "TOKEN", "value": value });
        let (status, answer) = w.send("POST", &w.owner, place, secret).await;
        assert_eq!(status, 201, "{answer}");
    }
    let audit = "SELECT id || ' ' || action || ' ' || COALESCE(resource_id, '') FROM audit_logs ORDER BY id";
    let audited = w.texts(audit).await;
    assert!(!audited.is_empty());
    let other_apps: Vec<String> =
        sqlx::query_scalar("SELECT 'secret ' || id FROM secrets WHERE project_id = 'p2'")
            .fetch_all(&w.pool)
            .await
            .unwrap();

    let (status, answer) = w.delete("lead", "/v1/projects/p1").await;
    assert_eq!(status, 200, "{answer}");

    let mut expected = vec![
        "app p2",
        "build b2",
        "file coin.apk",
        "log coin.apk",
        "member other",
        "pipeline pl3",
        "release r2",
    ];
    expected.extend(other_apps.iter().map(String::as_str));
    assert_eq!(w.kept().await, expected);
    assert_eq!(w.stored(), ["coin.apk"]);
    // The audit log keeps what happened to the app before, and who deleted it.
    let after = w.texts(audit).await;
    assert_eq!(after[..audited.len()], audited);
    let deleted = w
        .texts("SELECT actor_id || ' ' || resource_id FROM audit_logs WHERE action = 'project_deleted'")
        .await;
    assert_eq!(deleted, ["lead p1"]);
}

#[tokio::test]
async fn an_app_or_pipeline_with_a_build_under_way_is_not_deleted() {
    let w = world().await;
    w.finish_with_output("mac", "b1", "kite.apk").await;
    w.start_build("b3", "pl1", "mac").await;
    let before = w.kept().await;
    for status in ["queued", "scheduled", "assigned", "running"] {
        sqlx::query("UPDATE builds SET status = ?1 WHERE id = 'b3'")
            .bind(status)
            .execute(&w.pool)
            .await
            .unwrap();
        for path in ["/v1/projects/p1", "/v1/pipelines/pl1"] {
            let (code, refused) = w.delete("owner", path).await;
            assert_eq!(
                (code, &refused["code"]),
                (409, &json!("active_builds")),
                "{path} with a {status} build: {refused}"
            );
        }
    }
    assert_eq!(w.kept().await, before);
    assert_eq!(w.stored(), ["kite.apk"]);
}

#[tokio::test]
async fn an_app_stays_while_its_files_cannot_be_deleted() {
    let w = world().await;
    w.finish_with_output("mac", "b1", "kite.apk").await;
    let before = w.kept().await;

    w.store_files(false).await;
    let (status, refused) = w.delete("owner", "/v1/projects/p1").await;
    assert_eq!((status, &refused["code"]), (500, &json!("storage_error")));
    assert_eq!(w.kept().await, before);

    w.store_files(true).await;
    assert_eq!(w.delete("owner", "/v1/projects/p1").await.0, 200);
    assert!(w.stored().is_empty());
}

#[tokio::test]
async fn a_deleted_pipeline_leaves_the_builds_and_files_of_the_apps_other_pipelines() {
    let w = world().await;
    w.finish_with_output("mac", "b1", "kite.apk").await;
    w.start_build("b3", "pl2", "mac").await;
    w.finish_with_output("mac", "b3", "beta.apk").await;
    w.finish_with_output("mini", "b2", "coin.apk").await;

    let (status, answer) = w.delete("owner", "/v1/pipelines/pl1").await;
    assert_eq!(status, 200, "{answer}");

    assert_eq!(
        w.kept().await,
        [
            "app p1",
            "app p2",
            "build b2",
            "build b3",
            "file beta.apk",
            "file coin.apk",
            "log beta.apk",
            "log coin.apk",
            "member dev",
            "member lead",
            "member other",
            "pipeline pl2",
            "pipeline pl3",
        ]
    );
    assert_eq!(w.stored(), ["beta.apk", "coin.apk"]);
}

#[tokio::test]
async fn an_app_or_pipeline_is_not_deleted_while_a_release_of_it_is_in_progress() {
    let w = world().await;
    w.finish_with_output("mac", "b1", "kite.apk").await;
    w.finish_with_output("mini", "b2", "coin.apk").await;
    w.exec(RELEASES).await;
    let set_state = async |state: &str| {
        sqlx::query("UPDATE releases SET state = ?1 WHERE id = 'r1'")
            .bind(state)
            .execute(&w.pool)
            .await
            .unwrap();
    };
    let before = w.kept().await;
    for state in ["in_review", "rolling", "blocked"] {
        set_state(state).await;
        for path in ["/v1/projects/p1", "/v1/pipelines/pl1"] {
            for who in ["lead", "owner"] {
                let (status, refused) = w.delete(who, path).await;
                assert_eq!(
                    (status, &refused["code"]),
                    (409, &json!("releases_in_progress")),
                    "{path} by {who} with a {state} release: {refused}"
                );
            }
        }
    }
    assert_eq!(w.kept().await, before);
    assert_eq!(w.stored(), ["coin.apk", "kite.apk"]);

    // A promotion the store is asked for right now has no release yet.
    set_state("complete").await;
    w.exec(
        "INSERT INTO project_environments (id, project_id, env_key, name, store, track, created_at, updated_at) \
         VALUES ('live', 'p1', 'live', 'Live', 'google_play', 'production', 0, 0)",
    )
    .await;
    w.exec(
        "INSERT INTO environment_promotions \
           (id, project_id, build_id, environment_id, source_release_id, state, created_at, updated_at) \
         VALUES ('go', 'p1', 'b1', 'live', 'r1', 'promoting', 0, 0)",
    )
    .await;
    for path in ["/v1/projects/p1", "/v1/pipelines/pl1"] {
        let (status, refused) = w.delete("lead", path).await;
        assert_eq!(status, 409, "{path} during a promotion: {refused}");
    }
    w.exec("UPDATE environment_promotions SET state = 'completed'")
        .await;

    // Halted, nothing goes on in the store. The rollout of the other app,
    // which is still rolling, does not count.
    set_state("halted").await;
    let (status, answer) = w.delete("lead", "/v1/projects/p1").await;
    assert_eq!(status, 200, "{answer}");
}

#[tokio::test]
async fn only_an_apps_maintainers_and_admins_delete_it_or_its_pipelines() {
    let w = world().await;
    w.finish_with_output("mac", "b1", "kite.apk").await;
    let before = w.kept().await;
    for path in ["/v1/projects/p1", "/v1/pipelines/pl1"] {
        for (who, expected) in [("dev", 403), ("other", 404)] {
            let (status, answer) = w.delete(who, path).await;
            assert_eq!(status, expected, "{path} by {who}: {answer}");
        }
    }
    assert_eq!(w.kept().await, before);
    assert_eq!(w.stored(), ["kite.apk"]);

    for path in ["/v1/pipelines/pl1", "/v1/projects/p1"] {
        let (status, answer) = w.delete("lead", path).await;
        assert_eq!(status, 200, "{path}: {answer}");
    }
    assert!(w.stored().is_empty());
}

#[tokio::test]
async fn a_rollout_found_in_the_store_counts_and_a_rejected_release_does_not() {
    let w = world().await;
    // Found in the store: it has no build here.
    w.exec(
        "INSERT INTO releases (id, project_id, pipeline_id, store, track, state, origin, created_at, updated_at) \
         VALUES ('found', 'p1', 'pl1', 'google_play', 'production', 'rolling', 'adopted', 0, 0)",
    )
    .await;
    w.finish_with_output("mac", "b1", "kite.apk").await;
    for path in ["/v1/projects/p1", "/v1/pipelines/pl1"] {
        let (status, refused) = w.delete("lead", path).await;
        assert_eq!(
            (status, &refused["code"]),
            (409, &json!("releases_in_progress")),
            "{path}: {refused}"
        );
    }
    // The store refused it, and nothing in Oore can end it.
    w.exec("UPDATE releases SET state = 'rejected'").await;
    for path in ["/v1/pipelines/pl1", "/v1/projects/p1"] {
        let (status, answer) = w.delete("lead", path).await;
        assert_eq!(status, 200, "{path}: {answer}");
    }
}
