//! Sending a finished build to a store.
//!
//! The upload is a step retry (`step_retry`) of a build that never published:
//! a new build that uploads the files the first one stored. What a person
//! picked travels in its config snapshot, so the runner needs to know nothing
//! new and a workflow file needs no `publish`.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use oore_contract::{
    AppStoreDestination, AppStorePublishConfig, Build, BuildDestination, BuildDestinationState,
    GooglePlayPublishConfig, PUBLISH_APP_STORE_STEP, PUBLISH_PLAY_STEP, ReleaseStore,
    RerunBuildResponse, SendBuildRequest, is_valid_play_track,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::ProjectPermission;
use crate::util::{ApiFailure, bad_request, conflict, forbidden, not_found, store_error};

/// Where the snapshot keeps what a person picked.
pub(crate) const SNAPSHOT_KEY: &str = "send_to";
const APP_STORE_TRACK: &str = "app_store";
const TESTFLIGHT_TRACK: &str = "testflight";

/// Where a build goes, and the app's environment on that track, if any.
#[derive(Debug)]
pub(crate) struct Sending {
    to: SendBuildRequest,
    environment: Option<MatchingEnvironment>,
}

#[derive(Debug, sqlx::FromRow)]
struct MatchingEnvironment {
    id: String,
    approval_required: bool,
}

/// What a build's snapshot says about publishing.
const PUBLISHING_KEYS: [&str; 7] = [
    "publish_disabled",
    "publish_environments",
    "environment_approval",
    "app_store_review",
    "testflight_groups",
    "play_upload",
    "app_store_upload",
];

/// Leaves a copied snapshot as a workflow with publishing switched off
/// leaves it: no store or environment gets the build.
pub(crate) fn publish_nothing(snapshot: &mut Value) {
    let Some(fields) = snapshot.as_object_mut() else {
        return;
    };
    for key in PUBLISHING_KEYS {
        fields.remove(key);
    }
    fields.remove(SNAPSHOT_KEY);
    fields.insert("publish_disabled".to_string(), json!(true));
}

impl Sending {
    /// Replaces everything the source build's own file and pipeline said
    /// about publishing.
    pub(crate) fn write_to(&self, snapshot: &mut Value) {
        let Some(fields) = snapshot.as_object_mut() else {
            return;
        };
        for key in PUBLISHING_KEYS {
            fields.remove(key);
        }
        let (platform, upload) = match self.to.store {
            ReleaseStore::GooglePlay => ("android", "play_upload"),
            ReleaseStore::AppStore => ("ios", "app_store_upload"),
        };
        fields.insert(upload.to_string(), json!(true));
        fields.insert(SNAPSHOT_KEY.to_string(), json!(self.to));
        if let Some(environment) = &self.environment {
            fields.insert(
                "publish_environments".to_string(),
                json!({ platform: environment.id }),
            );
            if environment.approval_required {
                fields.insert("environment_approval".to_string(), json!(true));
            }
        }
    }

    pub(crate) fn says(&self) -> String {
        format!("upload to {}", store_name(self.to.store))
    }
}

fn store_name(store: ReleaseStore) -> &'static str {
    match store {
        ReleaseStore::GooglePlay => "Google Play",
        ReleaseStore::AppStore => "App Store Connect",
    }
}

fn step_of(store: ReleaseStore) -> &'static str {
    match store {
        ReleaseStore::GooglePlay => PUBLISH_PLAY_STEP,
        ReleaseStore::AppStore => PUBLISH_APP_STORE_STEP,
    }
}

/// What a job was sent with, when a person sent it to `store`.
async fn sent_to(
    pool: &SqlitePool,
    job_id: &str,
    store: ReleaseStore,
) -> anyhow::Result<Option<SendBuildRequest>> {
    let picked: Option<Option<String>> = sqlx::query_scalar(
        "SELECT json_extract(config_snapshot, '$.send_to') FROM builds \
         WHERE id = ?1 AND json_valid(config_snapshot)",
    )
    .bind(job_id)
    .fetch_optional(pool)
    .await?;
    let Some(picked) = picked.flatten() else {
        return Ok(None);
    };
    let picked: SendBuildRequest = serde_json::from_str(&picked)?;
    Ok(Some(picked).filter(|picked| picked.store == store))
}

pub(crate) struct ToGooglePlay(SendBuildRequest);

pub(crate) async fn google_play_of(
    pool: &SqlitePool,
    job_id: &str,
) -> anyhow::Result<Option<ToGooglePlay>> {
    Ok(sent_to(pool, job_id, ReleaseStore::GooglePlay)
        .await?
        .map(ToGooglePlay))
}

impl ToGooglePlay {
    pub(crate) fn apply(self, config: &mut GooglePlayPublishConfig) {
        config.enabled = true;
        config.track = self.0.track;
        config.draft = self.0.draft;
        config.rollout_percent = self.0.rollout_percent;
    }
}

pub(crate) struct ToAppStore(SendBuildRequest);

pub(crate) async fn app_store_of(
    pool: &SqlitePool,
    job_id: &str,
) -> anyhow::Result<Option<ToAppStore>> {
    Ok(sent_to(pool, job_id, ReleaseStore::AppStore)
        .await?
        .map(ToAppStore))
}

impl ToAppStore {
    /// A version waits for someone to send it for review: a first upload
    /// never submits an app by surprise.
    pub(crate) fn apply(self, config: &mut AppStorePublishConfig) {
        config.enabled = true;
        config.submit_for_review = false;
        config.phased_release = false;
        config.phased_release_policy = None;
        if self.0.track == APP_STORE_TRACK {
            config.destination = AppStoreDestination::AppStore;
            config.testflight_groups = Vec::new();
        } else {
            config.destination = AppStoreDestination::Testflight;
            config.testflight_groups = self.0.testflight_groups;
        }
    }
}

/// Where each upload of a build stands: a later build that ran it, or the
/// build's own step.
async fn uploads(pool: &SqlitePool, build: &Build, step: &str) -> anyhow::Result<Option<Upload>> {
    let own = build
        .step_results
        .iter()
        .flatten()
        .any(|result| result.name == step && result.status == "succeeded");
    if own {
        return Ok(Some(Upload {
            done: true,
            build_id: None,
        }));
    }
    for retry in crate::step_retry::retries_of(pool, &build.id).await? {
        if !retry.retry_steps.iter().any(|name| name == step) {
            continue;
        }
        let ended = crate::util::is_terminal_build_status(&retry.status);
        if !ended || retry.status == "succeeded" {
            return Ok(Some(Upload {
                done: ended,
                build_id: Some(retry.id),
            }));
        }
    }
    Ok(None)
}

#[derive(Debug, Serialize, Deserialize)]
struct Upload {
    done: bool,
    build_id: Option<String>,
}

/// The stores a finished build's files belong in, Google Play first.
pub(crate) async fn destinations(
    pool: &SqlitePool,
    build: &Build,
) -> anyhow::Result<Vec<BuildDestination>> {
    // A rehearsal has its own release, with the checks it made.
    if build.rehearsal || build.retry_steps.is_some() {
        return Ok(Vec::new());
    }
    if !crate::util::is_terminal_build_status(&build.status) {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for store in [ReleaseStore::GooglePlay, ReleaseStore::AppStore] {
        let Some(file) = crate::step_retry::file_for(pool, &build.id, store).await? else {
            continue;
        };
        let upload = uploads(pool, build, step_of(store)).await?;
        let state = match &upload {
            Some(upload) if upload.done => BuildDestinationState::Sent,
            Some(_) => BuildDestinationState::Sending,
            None if !file => BuildDestinationState::NoFile,
            None if connected(pool, build, store).await? => BuildDestinationState::Ready,
            None => BuildDestinationState::NotConnected,
        };
        found.push(BuildDestination {
            store,
            state,
            build_id: upload.and_then(|upload| upload.build_id),
            app_id: crate::step_retry::app_id_in(pool, &build.id, store).await?,
        });
    }
    Ok(found)
}

async fn connected(pool: &SqlitePool, build: &Build, store: ReleaseStore) -> anyhow::Result<bool> {
    match store {
        ReleaseStore::GooglePlay => {
            let config =
                crate::pipeline_publish::google_play_settings(pool, &build.pipeline_id).await?;
            Ok(!config.service_account_secret.trim().is_empty())
        }
        ReleaseStore::AppStore => {
            crate::app_store_publish::has_upload_key(pool, &build.pipeline_id).await
        }
    }
}

/// `POST /v1/builds/{build_id}/send` — upload a finished build's files to a
/// store.
pub async fn send_build(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(build_id): Path<String>,
    Json(mut to): Json<SendBuildRequest>,
) -> Result<(StatusCode, Json<RerunBuildResponse>), ApiFailure> {
    let pool = &state.db;
    let row = sqlx::query("SELECT * FROM builds WHERE id = ?1")
        .bind(&build_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| store_error("Failed to fetch build", e))?
        .ok_or_else(|| not_found("not_found", "Build not found"))?;
    let build = crate::builds::row_to_build(&row);
    crate::project_rbac::require_project_access(
        pool,
        &auth.0,
        &build.project_id,
        ProjectPermission::TriggerBuild,
    )
    .await?;
    check(&mut to)?;

    let destination = destinations(pool, &build)
        .await
        .map_err(|e| store_error("Failed to check where the build can go", e))?
        .into_iter()
        .find(|destination| destination.store == to.store);
    let store = store_name(to.store);
    let refusal = match destination.map(|destination| destination.state) {
        Some(BuildDestinationState::Ready) => None,
        Some(BuildDestinationState::NotConnected) => Some(format!(
            "The app has no key for {store} yet. Connect it on the app's Releases tab"
        )),
        Some(BuildDestinationState::Sending) => {
            Some(format!("This build is already on its way to {store}"))
        }
        Some(BuildDestinationState::Sent) => Some(format!(
            "{store} already has this build. Promote its release to move it to another track"
        )),
        Some(BuildDestinationState::NoFile) | None => Some(match to.store {
            ReleaseStore::GooglePlay => {
                "Google Play takes an App Bundle (.aab), and this build made none. Build with `flutter build appbundle`".to_string()
            }
            ReleaseStore::AppStore => {
                "The App Store takes an IPA signed for the App Store, and this build made none. Add iOS signing files and build again".to_string()
            }
        }),
    };
    if let Some(message) = refusal {
        return Err(conflict("cannot_send", message));
    }
    let freeze = crate::release_freezes::active_freeze(pool, &build.project_id)
        .await
        .map_err(|e| store_error("Failed to check release freezes", e))?;
    if let Some(freeze) = freeze {
        return Err(conflict(
            "release_frozen",
            format!(
                "Releases are frozen for this app ({}). Store uploads wait until the freeze ends.",
                freeze.reason
            ),
        ));
    }

    let environment = matching_environment(pool, &build.project_id, &to)
        .await
        .map_err(|e| store_error("Failed to load the app's release path", e))?;
    // What the public gets takes the same role as promoting into that track,
    // unless someone else approves it first.
    let approved_later = environment
        .as_ref()
        .is_some_and(|environment| environment.approval_required);
    if reaches_the_public(&to) && !approved_later {
        crate::project_rbac::require_project_access(
            pool,
            &auth.0,
            &build.project_id,
            ProjectPermission::ManageReleases,
        )
        .await
        .map_err(|error| match error.0 {
            StatusCode::FORBIDDEN => forbidden(
                "forbidden",
                format!(
                    "Sending to {store} {} reaches the public, which takes the maintainer role. Send it to testers first, or ask a maintainer",
                    to.track
                ),
            ),
            _ => error,
        })?;
    }
    let steps = vec![step_of(to.store).to_string()];
    let sending = Sending { to, environment };
    let build =
        crate::builds::queue_rerun(&state, &auth, build_id, Some(steps), Some(&sending)).await?;
    Ok((StatusCode::CREATED, Json(RerunBuildResponse { build })))
}

/// Whether people outside the team can get the build without another step.
fn reaches_the_public(to: &SendBuildRequest) -> bool {
    match to.store {
        ReleaseStore::GooglePlay => !to.draft && crate::environments::play_track_stages(&to.track),
        ReleaseStore::AppStore => to.track == APP_STORE_TRACK,
    }
}

fn check(to: &mut SendBuildRequest) -> Result<(), ApiFailure> {
    to.track = to.track.trim().to_string();
    to.testflight_groups = to
        .testflight_groups
        .iter()
        .map(|group| group.trim().to_string())
        .filter(|group| !group.is_empty())
        .collect();
    match to.store {
        ReleaseStore::GooglePlay => {
            if !is_valid_play_track(&to.track) {
                return Err(bad_request(
                    "invalid_track",
                    "The track must be internal, closed, open, production or a custom track name",
                ));
            }
            if let Some(percent) = to.rollout_percent {
                if !(percent > 0.0 && percent <= 100.0) {
                    return Err(bad_request(
                        "invalid_rollout",
                        "The rollout must be more than 0 and at most 100 percent",
                    ));
                }
                if percent < 100.0 && !crate::environments::play_track_stages(&to.track) {
                    return Err(bad_request(
                        "invalid_rollout",
                        "Google Play only rolls out in steps on production and open testing",
                    ));
                }
            }
        }
        ReleaseStore::AppStore => {
            if to.track != APP_STORE_TRACK && to.track != TESTFLIGHT_TRACK {
                return Err(bad_request(
                    "invalid_track",
                    "The track must be testflight or app_store",
                ));
            }
        }
    }
    Ok(())
}

/// The app's environment that stands for the same track, whose rollout and
/// approval rules hold however a build gets there. A draft reaches nobody, so
/// only its approval rule holds.
async fn matching_environment(
    pool: &SqlitePool,
    project_id: &str,
    to: &SendBuildRequest,
) -> sqlx::Result<Option<MatchingEnvironment>> {
    let track = match (to.store, to.testflight_groups.as_slice()) {
        (ReleaseStore::AppStore, [group]) if to.track == TESTFLIGHT_TRACK => group,
        _ => &to.track,
    };
    sqlx::query_as(
        "SELECT id, approval_required FROM project_environments \
         WHERE project_id = ?1 AND store = ?2 AND track = ?3 \
         ORDER BY approval_required DESC, position LIMIT 1",
    )
    .bind(project_id)
    .bind(to.store.as_str())
    .bind(track)
    .fetch_optional(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool(steps: Value) -> SqlitePool {
        let pool = crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'App', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'release', 0, 0)",
        ])
        .await;
        insert_build(&pool, "b1", 1, "succeeded", None, json!({}), steps).await;
        pool
    }

    async fn insert_build(
        pool: &SqlitePool,
        id: &str,
        number: i64,
        status: &str,
        source: Option<&str>,
        snapshot: Value,
        steps: Value,
    ) {
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
             config_snapshot, step_results, source_build_id, queued_at, created_at, updated_at) \
             VALUES (?1, 'p1', 'pl1', ?2, ?3, 'manual', ?4, ?5, ?6, 0, 0, 0)",
        )
        .bind(id)
        .bind(number)
        .bind(status)
        .bind(snapshot.to_string())
        .bind(steps.to_string())
        .bind(source)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn store(pool: &SqlitePool, name: &str, kind: &str, metadata: Value) {
        sqlx::query(
            "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, metadata, created_at) \
             VALUES (?1, 'b1', ?1, ?2, ?1, ?3, 0)",
        )
        .bind(name)
        .bind(kind)
        .bind(metadata.to_string())
        .execute(pool)
        .await
        .unwrap();
    }

    async fn connect_play(pool: &SqlitePool) {
        sqlx::query(
            "INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, created_at, updated_at) \
             VALUES ('t1', 'pl1', 'google_play', 0, \
               '{\"enabled\":false,\"service_account_secret\":\"PLAY\",\"track\":\"internal\"}', 0, 0)",
        )
        .execute(pool)
        .await
        .unwrap();
    }

    async fn stands(pool: &SqlitePool) -> Vec<(ReleaseStore, BuildDestinationState)> {
        let row = sqlx::query("SELECT * FROM builds WHERE id = 'b1'")
            .fetch_one(pool)
            .await
            .unwrap();
        destinations(pool, &crate::builds::row_to_build(&row))
            .await
            .unwrap()
            .into_iter()
            .map(|found| (found.store, found.state))
            .collect()
    }

    fn to_play(track: &str) -> SendBuildRequest {
        serde_json::from_value(json!({ "store": "google_play", "track": track })).unwrap()
    }

    #[tokio::test]
    async fn a_build_says_what_stands_between_it_and_each_store() {
        use BuildDestinationState::*;
        use ReleaseStore::*;
        let pool = pool(json!([])).await;
        assert!(stands(&pool).await.is_empty(), "no app files, no stores");

        store(&pool, "app-release.apk", "apk", json!({})).await;
        store(&pool, "Runner.ipa", "ipa", json!({})).await;
        assert_eq!(
            stands(&pool).await,
            [(GooglePlay, NoFile), (AppStore, NoFile)]
        );

        let app = json!({ "android_app": { "package_name": "com.example.android" } });
        store(&pool, "app-release.aab", "aab", app).await;
        store(
            &pool,
            "Store.ipa",
            "ipa",
            json!({
                "ios_signing": { "effective_export_method": "app-store-connect" },
                "ios_app": { "bundle_identifier": "com.example", "version": "1.0.0", "build_number": "1" },
            }),
        )
        .await;
        assert_eq!(
            stands(&pool).await,
            [(GooglePlay, NotConnected), (AppStore, NotConnected)]
        );
        for (store, app) in [
            (GooglePlay, "com.example.android"),
            (AppStore, "com.example"),
        ] {
            let named = crate::step_retry::app_id_in(&pool, "b1", store).await;
            assert_eq!(named.unwrap().as_deref(), Some(app));
        }

        connect_play(&pool).await;
        assert_eq!(stands(&pool).await[0], (GooglePlay, Ready));

        let upload = json!({ "retry_steps": [PUBLISH_PLAY_STEP] });
        insert_build(
            &pool,
            "b2",
            2,
            "failed",
            Some("b1"),
            upload.clone(),
            json!([]),
        )
        .await;
        assert_eq!(
            stands(&pool).await[0],
            (GooglePlay, Ready),
            "a failed upload can be sent again"
        );
        insert_build(&pool, "b3", 3, "running", Some("b1"), upload, json!([])).await;
        assert_eq!(stands(&pool).await[0], (GooglePlay, Sending));
        sqlx::query("UPDATE builds SET status = 'succeeded' WHERE id = 'b3'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(stands(&pool).await[0], (GooglePlay, Sent));
    }

    #[test]
    fn a_snapshot_told_to_publish_nothing_keeps_no_upload() {
        let mut snapshot = json!({
            "repository_id": "r1",
            "publish_environments": { "android": "production" },
            "environment_approval": true,
            "app_store_review": { "submit": true },
            "testflight_groups": ["Everyone"],
            "play_upload": true,
            "app_store_upload": true,
            SNAPSHOT_KEY: { "store": "google_play" },
        });
        publish_nothing(&mut snapshot);
        assert_eq!(
            snapshot,
            json!({ "repository_id": "r1", "publish_disabled": true })
        );
    }

    #[tokio::test]
    async fn what_a_person_picked_replaces_what_the_pipeline_saved() {
        let pool = pool(json!([])).await;
        connect_play(&pool).await;
        let mut snapshot = json!({
            "publish_disabled": true,
            "publish_environments": { "android": "old" },
            "app_store_upload": true,
        });
        let sending = Sending {
            to: SendBuildRequest {
                draft: true,
                ..to_play("closed")
            },
            environment: None,
        };
        sending.write_to(&mut snapshot);
        for gone in [
            "publish_disabled",
            "publish_environments",
            "app_store_upload",
        ] {
            assert!(snapshot.get(gone).is_none(), "{gone}");
        }
        insert_build(&pool, "b2", 2, "queued", Some("b1"), snapshot, json!([])).await;

        let mut config = crate::pipeline_publish::google_play_settings(&pool, "pl1")
            .await
            .unwrap();
        let picked = google_play_of(&pool, "b2").await.unwrap();
        picked.unwrap().apply(&mut config);
        assert_eq!(
            (config.enabled, config.track.as_str(), config.draft),
            (true, "closed", true)
        );
        assert!(app_store_of(&pool, "b2").await.unwrap().is_none());
        assert!(google_play_of(&pool, "b1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn the_apps_own_step_on_that_track_keeps_its_approval_rule() {
        let pool = pool(json!([])).await;
        sqlx::query(
            "INSERT INTO project_environments (id, project_id, env_key, name, position, store, track, \
             approval_required, policy_json, created_at, updated_at) \
             VALUES ('e1', 'p1', 'production', 'Production', 0, 'google_play', 'production', 1, '{}', 0, 0)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let to = to_play("production");
        let environment = matching_environment(&pool, "p1", &to).await.unwrap();
        let mut snapshot = json!({});
        Sending { to, environment }.write_to(&mut snapshot);
        assert_eq!(snapshot["environment_approval"], json!(true));
        assert_eq!(snapshot["publish_environments"]["android"], json!("e1"));
        assert!(
            matching_environment(&pool, "p1", &to_play("internal"))
                .await
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn only_what_the_public_gets_asks_for_more_than_a_build_permission() {
        assert!(reaches_the_public(&to_play("production")));
        assert!(reaches_the_public(&to_play("open")));
        assert!(!reaches_the_public(&to_play("internal")));
        assert!(!reaches_the_public(&SendBuildRequest {
            draft: true,
            ..to_play("production")
        }));
        let to_apple = |track: &str| SendBuildRequest {
            store: ReleaseStore::AppStore,
            ..to_play(track)
        };
        assert!(reaches_the_public(&to_apple(APP_STORE_TRACK)));
        assert!(!reaches_the_public(&to_apple(TESTFLIGHT_TRACK)));
    }

    #[test]
    fn a_rollout_in_steps_needs_a_track_that_has_them() {
        let asks = |track: &str, percent: f64| {
            check(&mut SendBuildRequest {
                rollout_percent: Some(percent),
                ..to_play(track)
            })
            .is_ok()
        };
        assert!(asks("production", 5.0));
        assert!(asks("internal", 100.0));
        assert!(!asks("internal", 5.0));
        assert!(!asks("production", 0.0));
        assert!(check(&mut to_play("no such track")).is_err());
    }
}
