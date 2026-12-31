use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use oore_contract::{
    GooglePlayPublishConfig, GooglePlayReleaseNotesSource, OkResponse, ProjectEnvironment,
    PublishStore, ReleaseState, ReleaseStore, RunnerPublishPlan, RunnerPublishResult,
    RunnerRehearsalPlan, StoreProblem, StoreProblemCode,
};
use sqlx::{Row, SqlitePool};
use tracing::{error, info, warn};

use crate::AppState;
use crate::releases::{
    NewRelease, ReleaseActor, ReleaseDeps, find_build_release, finish_create, insert_release,
};
use crate::runners::{RunnerAuth, require_active_job_signing_grant};
use crate::util::{ApiResult, internal_err, store_error};

/// Why a version Play Console holds shows as blocked.
pub(crate) const HELD_UPLOAD_REASON: &str = "Uploaded, but Play Console holds the change until someone sends it for review. \
     Open Publishing overview in Play Console and press Send for review, then mark it sent here.";

pub(crate) const PLAY_CHECK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The pipeline's Google Play settings as uploads use them: an empty service
/// account secret or a missing package is filled in from the app's Google
/// Play connection. Pipelines of an app without one keep their own values.
pub(crate) async fn load_google_play(
    pool: &SqlitePool,
    pipeline_id: &str,
) -> anyhow::Result<Option<(GooglePlayPublishConfig, i64)>> {
    let Some((mut config, updated_at)) = load_google_play_stored(pool, pipeline_id).await? else {
        return Ok(None);
    };
    if let Some(connection) =
        crate::store_connections::pipeline_google_play_connection(pool, pipeline_id).await?
    {
        if config.service_account_secret.trim().is_empty() {
            config.service_account_secret = connection.service_account_secret;
        }
        if config.package_name.is_none() {
            config.package_name = connection.package_name;
        }
    }
    Ok(Some((config, updated_at)))
}

/// The pipeline's Google Play settings as saved, where an empty service
/// account secret means the app's connection.
pub(crate) async fn load_google_play_stored(
    pool: &SqlitePool,
    pipeline_id: &str,
) -> anyhow::Result<Option<(GooglePlayPublishConfig, i64)>> {
    let row = sqlx::query(
        "SELECT config, updated_at FROM pipeline_publish_targets \
         WHERE pipeline_id = ?1 AND store = 'google_play'",
    )
    .bind(pipeline_id)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        let config: String = row.get("config");
        Ok((serde_json::from_str(&config)?, row.get("updated_at")))
    })
    .transpose()
}

#[derive(Debug)]
pub(crate) struct PlayCheck {
    pub ok: bool,
    pub problem: Option<StoreProblem>,
    pub message: String,
    pub service_account_email: Option<String>,
}

impl PlayCheck {
    fn failed(
        code: StoreProblemCode,
        short: &str,
        message: impl Into<String>,
        service_account_email: Option<String>,
    ) -> Self {
        let message = message.into();
        Self {
            ok: false,
            problem: Some(StoreProblem {
                code,
                message: short.to_string(),
                detail: Some(message.clone()),
                account: service_account_email.clone(),
                fix_url: None,
            }),
            message,
            service_account_email,
        }
    }

    fn refused(error: &anyhow::Error, service_account_email: Option<String>) -> Self {
        Self {
            ok: false,
            problem: Some(crate::store_problem::explain(
                "Google Play",
                service_account_email.clone(),
                error,
            )),
            message: format!("{error:#}"),
            service_account_email,
        }
    }
}

/// Each step an upload depends on, stopping at the first that fails: the
/// secret exists, holds a service account key, Google accepts the key, and
/// the account can open an edit for the app.
///
/// No edit is opened while a build uploads the app: a new edit invalidates
/// the open edit of the same account, which would fail the build's commit.
/// The check then says so instead of passing or failing the account.
pub(crate) async fn check_play_credentials(
    pool: &SqlitePool,
    http: &reqwest::Client,
    api_base: &str,
    secret_name: &str,
    service_account: Option<&str>,
    package_name: Option<&str>,
) -> PlayCheck {
    let Some(service_account) = service_account else {
        return PlayCheck::failed(
            StoreProblemCode::KeyInvalid,
            "This account's key is not stored",
            format!(
                "No secret named {secret_name} is stored. Add it to the app or to the shared credentials."
            ),
            None,
        );
    };
    let Ok(email) = oore_google_play::service_account_email(service_account) else {
        return PlayCheck::failed(
            StoreProblemCode::KeyInvalid,
            "This is not a Google service account key",
            format!(
                "{secret_name} does not hold a Google service account JSON key. Store the whole key file downloaded from Google Cloud."
            ),
            None,
        );
    };
    let token = match oore_google_play::access_token(http, service_account).await {
        Ok(token) => token,
        Err(error) => return PlayCheck::refused(&error, Some(email)),
    };
    let Some(package_name) = package_name else {
        return PlayCheck::failed(
            StoreProblemCode::AppUnknown,
            "The app's package name is missing",
            "Google accepted the key, but Oore does not know which app to check. Add the package name to the app's Google Play connection.",
            Some(email),
        );
    };
    match open_and_discard_edit(pool, http, api_base, &token, package_name).await {
        Ok(true) => PlayCheck {
            ok: true,
            problem: None,
            message: format!("{email} can publish {package_name} on Google Play."),
            service_account_email: Some(email),
        },
        Ok(false) => PlayCheck::failed(
            StoreProblemCode::Unavailable,
            "Not checked while a build uploads this app",
            format!(
                "Google accepted the key. Whether {email} can publish {package_name} was not checked: a build is uploading this app to Google Play, and a check now would make its upload fail. Check again when the build has finished."
            ),
            Some(email),
        ),
        Err(error) => PlayCheck::refused(&error, Some(email)),
    }
}

/// Opens an edit for the app and discards it. `false` when it opened none
/// because a build is uploading the app: the runner has an edit open then,
/// and a new edit of the same account would invalidate it.
async fn open_and_discard_edit(
    pool: &SqlitePool,
    http: &reqwest::Client,
    api_base: &str,
    token: &str,
    package_name: &str,
) -> anyhow::Result<bool> {
    let lock = crate::release_store::play_edit_lock(package_name);
    let _edit = lock.lock().await;
    // Uploads are found through the apps Oore knows, so pick up an app set
    // up since the last vitals pass first, as the store sync does.
    if let Err(error) = crate::store_vitals::discover_apps(pool).await {
        warn!(
            ?error,
            "failed to discover store apps before the Google Play check"
        );
    }
    if crate::release_store::play_upload_running(pool, package_name).await? {
        return Ok(false);
    }
    let edits =
        oore_google_play::PlayEdits::insert_at(http, api_base, api_base, token, package_name)
            .await?;
    // An uncommitted edit also expires on its own, so a failed delete does
    // not fail the check.
    if let Err(error) = edits.delete().await {
        warn!(%error, "failed to discard the Google Play check edit");
    }
    Ok(true)
}

/// The environment a build's `publish.environment` names for `platform`,
/// read now so its current track and policy apply: `None` when it names
/// none, `Some(None)` when the environment was deleted since, so the upload
/// fails its publish step instead of falling back to the pipeline's settings.
pub(crate) async fn job_environment(
    pool: &SqlitePool,
    job_id: &str,
    platform: &str,
) -> anyhow::Result<Option<Option<ProjectEnvironment>>> {
    let Some(environment_id) =
        crate::signing_identities::job_publish_environment(pool, job_id, platform).await?
    else {
        return Ok(None);
    };
    let project_id: String = sqlx::query_scalar("SELECT project_id FROM builds WHERE id = ?1")
        .bind(job_id)
        .fetch_one(pool)
        .await?;
    match crate::environments::load_environment(pool, &project_id, &environment_id).await {
        Ok(environment) => Ok(Some(Some(environment))),
        Err(crate::environments::EnvironmentError::NotFound(_)) => Ok(Some(None)),
        Err(error) => Err(anyhow::anyhow!("{error:?}")),
    }
}

/// The settings a pipeline works on Google Play with: its saved ones, or the
/// file's defaults with the app's connection.
pub(crate) async fn google_play_settings(
    pool: &SqlitePool,
    pipeline_id: &str,
) -> anyhow::Result<GooglePlayPublishConfig> {
    match load_google_play(pool, pipeline_id).await? {
        Some((config, _)) => Ok(config),
        None => google_play_from_connection(pool, pipeline_id).await,
    }
}

/// The file's defaults with the app's Google Play connection. The service
/// account is empty when the app has none.
async fn google_play_from_connection(
    pool: &SqlitePool,
    pipeline_id: &str,
) -> anyhow::Result<GooglePlayPublishConfig> {
    let mut config = GooglePlayPublishConfig::from_file_defaults();
    if let Some(connection) =
        crate::store_connections::pipeline_google_play_connection(pool, pipeline_id).await?
    {
        config.service_account_secret = connection.service_account_secret;
        config.package_name = connection.package_name;
    }
    Ok(config)
}

/// Google Play settings for a build's own upload: what the pipeline saved,
/// or the app's connection when the build's file asks for the upload.
async fn job_google_play(
    pool: &SqlitePool,
    job_id: &str,
    pipeline_id: &str,
) -> anyhow::Result<Option<GooglePlayPublishConfig>> {
    if let Some(send) = crate::build_send::google_play_of(pool, job_id).await? {
        let mut config = google_play_settings(pool, pipeline_id).await?;
        send.apply(&mut config);
        return Ok(Some(config).filter(|config| !config.service_account_secret.trim().is_empty()));
    }
    if let Some((config, _)) = load_google_play(pool, pipeline_id)
        .await?
        .filter(|(config, _)| config.enabled && !config.service_account_secret.trim().is_empty())
    {
        return Ok(Some(config));
    }
    if !crate::signing_identities::job_play_upload(pool, job_id).await? {
        return Ok(None);
    }
    Ok(Some(google_play_from_connection(pool, pipeline_id).await?)
        .filter(|config| !config.service_account_secret.trim().is_empty()))
}

/// Google Play settings for an upload to `environment`: its track and
/// rollout policy over the pipeline's Google Play settings, or the file
/// defaults with the app's Google Play connection. `None` without a service
/// account to upload with.
pub(crate) async fn environment_google_play(
    pool: &SqlitePool,
    pipeline_id: &str,
    environment: &ProjectEnvironment,
) -> anyhow::Result<Option<GooglePlayPublishConfig>> {
    let mut config = google_play_settings(pool, pipeline_id).await?;
    if config.service_account_secret.trim().is_empty() {
        return Ok(None);
    }
    let policy = &environment.rollout_policy;
    config.enabled = true;
    config.track = environment.track.clone();
    config.draft = false;
    config.rollout_percent = policy
        .steps
        .first()
        .copied()
        .filter(|first| *first < 1.0 && crate::environments::play_track_stages(&environment.track))
        .map(oore_contract::pipeline_config::play_rollout_percent);
    config.rollout_policy = Some(policy.clone());
    Ok(Some(config))
}

/// An upload to an App Store environment: the `app_store` track attaches
/// the build to the App Store version, with the environment's review and
/// phased release choices; another track is a TestFlight group.
pub(crate) fn apply_app_store_environment(
    config: &mut oore_contract::AppStorePublishConfig,
    environment: &ProjectEnvironment,
) {
    if environment.track == "app_store" {
        config.destination = oore_contract::AppStoreDestination::AppStore;
        config.submit_for_review = environment.submit_for_review;
        config.phased_release = environment.rollout_policy.steps.len() > 1;
        config.phased_release_policy = environment.rollout_policy.phased_release_policy.clone();
    } else {
        config.destination = oore_contract::AppStoreDestination::Testflight;
        config.testflight_groups = vec![environment.track.clone()];
        config.submit_for_review = false;
        config.phased_release = false;
        config.phased_release_policy = None;
    }
}

async fn runner_account(
    pool: &SqlitePool,
    pipeline_id: &str,
    config: &GooglePlayPublishConfig,
) -> anyhow::Result<String> {
    let project_id: String = sqlx::query_scalar("SELECT project_id FROM pipelines WHERE id = ?1")
        .bind(pipeline_id)
        .fetch_one(pool)
        .await?;
    let account = &config.service_account_secret;
    crate::secrets::runner_secret_name(pool, &project_id, pipeline_id, account).await
}

/// `GET /v1/runners/{runner_id}/jobs/{job_id}/publish` — publish work for an
/// active job.
pub async fn get_job_publish_plan(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id)): Path<(String, String)>,
    runner_auth: RunnerAuth,
    headers: HeaderMap,
) -> ApiResult<RunnerPublishPlan> {
    runner_auth.require(&runner_id)?;
    let pipeline_id =
        require_active_job_signing_grant(&state.db, &job_id, &runner_id, &headers).await?;
    let disabled = crate::signing_identities::job_publish_disabled(&state.db, &job_id).await?;

    // The version's release notes go to Google Play; the build's commit
    // list (with authors) never does.
    let version_notes = crate::version_notes::sendable_for_build(&state.db, &job_id)
        .await
        .map_err(|e| store_error("Failed to load the release notes", e))?;
    let android_environment = job_environment(&state.db, &job_id, "android")
        .await
        .map_err(|e| store_error("Failed to load the build's environment", e))?;
    let ios_environment = job_environment(&state.db, &job_id, "ios")
        .await
        .map_err(|e| store_error("Failed to load the build's environment", e))?;
    let google_play = match &android_environment {
        Some(Some(environment)) => environment_google_play(&state.db, &pipeline_id, environment)
            .await
            .map_err(|e| store_error("Failed to load publish settings", e))?,
        Some(None) => None,
        None => job_google_play(&state.db, &job_id, &pipeline_id)
            .await
            .map_err(|e| store_error("Failed to load publish settings", e))?,
    };

    let mut job_app_store = crate::signing_identities::job_app_store(&state.db, &job_id)
        .await
        .map_err(|e| store_error("Failed to load App Store publish settings", e))?;
    // An environment upload runs whatever the pipeline's App Store settings say.
    job_app_store.file_upload |= ios_environment.is_some();
    let mut app_store = crate::app_store_publish::runner_plan(
        &state.db,
        &state.encryption_key,
        &pipeline_id,
        job_app_store,
    )
    .await
    .map_err(|e| store_error("Failed to load App Store publish settings", e))?;
    match &ios_environment {
        Some(Some(environment)) => {
            if let Some(plan) = app_store.as_mut() {
                apply_app_store_environment(&mut plan.config, environment);
            }
        }
        Some(None) => app_store = None,
        None => {
            if let Some(plan) = app_store.as_mut()
                && let Some(send) = crate::build_send::app_store_of(&state.db, &job_id)
                    .await
                    .map_err(|e| store_error("Failed to load publish settings", e))?
            {
                send.apply(&mut plan.config);
            }
        }
    }
    // The runner gets a decided pre-flight level, not `auto`, and the name it
    // finds the account under.
    let mut google_play = google_play;
    if let Some(config) = google_play.as_mut() {
        config.service_account_secret = runner_account(&state.db, &pipeline_id, config)
            .await
            .map_err(|e| store_error("Failed to load publish settings", e))?;
        config.preflight =
            crate::store_readiness::resolve_preflight(&state.db, &pipeline_id, config.preflight)
                .await;
    }
    // A pipeline that reads Play notes from repository files keeps them;
    // otherwise Play gets the version's notes in its notes language.
    let changelog = match (google_play.as_mut(), version_notes) {
        (Some(config), _) if config.release_notes == GooglePlayReleaseNotesSource::RepoFiles => {
            None
        }
        (Some(config), Some(notes)) => {
            config.release_notes = GooglePlayReleaseNotesSource::Changelog;
            config.release_notes_dir = None;
            Some(notes.text)
        }
        (Some(config), None) => {
            config.release_notes = GooglePlayReleaseNotesSource::None;
            None
        }
        (None, notes) => notes.map(|notes| notes.text),
    };
    let workflow_groups = crate::signing_identities::job_testflight_groups(&state.db, &job_id)
        .await
        .map_err(|e| store_error("Failed to load publish settings", e))?;
    if let Some(plan) = app_store.as_mut() {
        // An environment's TestFlight group is its track; workflow groups
        // apply to the pipeline's own uploads.
        if let Some(groups) = workflow_groups.filter(|_| ios_environment.is_none())
            && plan.config.destination == oore_contract::AppStoreDestination::Testflight
        {
            plan.config.testflight_groups = groups;
        }
        plan.config.preflight = crate::store_readiness::resolve_preflight(
            &state.db,
            &pipeline_id,
            plan.config.preflight,
        )
        .await;
    }

    let (project_id, snapshot): (String, Option<String>) =
        sqlx::query_as("SELECT project_id, config_snapshot FROM builds WHERE id = ?1")
            .bind(&job_id)
            .fetch_one(&state.db)
            .await
            .map_err(|e| store_error("Failed to load publish settings", e))?;
    let rehearsal = snapshot
        .and_then(|snapshot| serde_json::from_str::<serde_json::Value>(&snapshot).ok())
        .is_some_and(|snapshot| crate::builds::snapshot_rehearsal(&snapshot));
    if rehearsal {
        // Checked, not uploaded. The top level stays off so a runner that
        // predates rehearsals uploads nothing.
        return Ok(Json(RunnerPublishPlan {
            changelog,
            google_play: None,
            app_store: None,
            disabled: true,
            frozen: None,
            rehearsal: Some(RunnerRehearsalPlan {
                disabled,
                google_play,
                app_store,
            }),
        }));
    }
    let frozen = crate::release_freezes::active_freeze(&state.db, &project_id)
        .await
        .map_err(|e| store_error("Failed to load release freezes", e))?
        .map(|freeze| freeze.reason);
    let held = disabled || frozen.is_some();
    Ok(Json(RunnerPublishPlan {
        changelog,
        google_play: google_play.filter(|_| !held),
        app_store: app_store.filter(|_| !held),
        disabled,
        frozen,
        rehearsal: None,
    }))
}

/// `POST /v1/runners/{runner_id}/jobs/{job_id}/publish-results` — record a
/// completed store upload.
///
/// The runner retries until this succeeds, so a failure to record the release
/// is an error, and a repeated report finds the release it already created.
pub async fn report_job_publish_result(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id)): Path<(String, String)>,
    runner_auth: RunnerAuth,
    headers: HeaderMap,
    Json(result): Json<RunnerPublishResult>,
) -> ApiResult<OkResponse> {
    runner_auth.require(&runner_id)?;
    let pipeline_id =
        require_active_job_signing_grant(&state.db, &job_id, &runner_id, &headers).await?;
    info!(
        build_id = %job_id,
        store = ?result.store,
        track = %result.track,
        version_code = result.version_code,
        "runner reported a store upload"
    );

    let recorded = match result.store {
        PublishStore::GooglePlay => {
            record_play_release(ReleaseDeps::from(&*state), &job_id, &pipeline_id, &result).await
        }
        PublishStore::AppStore => {
            crate::app_store_publish::record_upload(ReleaseDeps::from(&*state), &job_id, &result)
                .await
        }
    };
    let release_id = match recorded {
        Ok(Some(release_id)) => release_id,
        Ok(None) => {
            info!(build_id = %job_id, "store upload already recorded");
            return Ok(Json(OkResponse { ok: true }));
        }
        Err(error) => {
            error!(build_id = %job_id, error = ?error, "failed to record the store release");
            let details = serde_json::json!({
                "build_id": &job_id,
                "pipeline_id": &pipeline_id,
                "runner_id": &runner_id,
                "result": &result,
                "error": format!("{error:#}"),
            })
            .to_string();
            crate::store::audit_event(
                &state.db,
                None,
                "store_upload_record_failed",
                "build",
                Some(&job_id),
                Some(&details),
            )
            .await;
            return Err(internal_err(
                "release_record_failed",
                format!("The store upload finished, but the release was not recorded: {error:#}"),
            ));
        }
    };

    let details = serde_json::json!({
        "build_id": &job_id,
        "pipeline_id": &pipeline_id,
        "runner_id": &runner_id,
        "release_id": &release_id,
        "result": &result,
    })
    .to_string();
    crate::store::audit_event(
        &state.db,
        None,
        "store_upload_completed",
        "build",
        Some(&job_id),
        Some(&details),
    )
    .await;
    Ok(Json(OkResponse { ok: true }))
}

/// Create the release record for a finished Play upload, unless this build
/// already has one. A draft is recorded as paused at 0% so nothing rolls out
/// until a maintainer resumes it. Returns the new release's id.
pub(crate) async fn record_play_release(
    deps: ReleaseDeps<'_>,
    build_id: &str,
    pipeline_id: &str,
    result: &RunnerPublishResult,
) -> anyhow::Result<Option<String>> {
    let project_id: String = sqlx::query_scalar("SELECT project_id FROM builds WHERE id = ?1")
        .bind(build_id)
        .fetch_one(deps.pool)
        .await?;
    let environment = job_environment(deps.pool, build_id, "android")
        .await?
        .flatten();
    let policy = match &environment {
        Some(environment) => environment.rollout_policy.clone(),
        None => load_google_play(deps.pool, pipeline_id)
            .await?
            .and_then(|(config, _)| config.rollout_policy)
            .unwrap_or_default(),
    };
    let (release_state, rollout_fraction) = match result.status.as_str() {
        // Play Console keeps the change unsent: nothing reaches users until
        // someone presses "Send for review", so the release is blocked.
        _ if result.held_for_review => (
            ReleaseState::Blocked,
            if result.status == "completed" {
                1.0
            } else {
                result.rollout_fraction.unwrap_or(0.0)
            },
        ),
        "completed" => (ReleaseState::Complete, 1.0),
        "draft" => (ReleaseState::Paused, 0.0),
        _ => (
            ReleaseState::Rolling,
            result.rollout_fraction.unwrap_or(1.0),
        ),
    };
    let reason = if result.held_for_review {
        HELD_UPLOAD_REASON
    } else {
        "uploaded by the runner"
    };
    let mut tx = deps.pool.begin_with("BEGIN IMMEDIATE").await?;
    if find_build_release(&mut tx, build_id, ReleaseStore::GooglePlay)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    // The store check may have found this upload before its report came in.
    sqlx::query(
        "DELETE FROM releases
         WHERE project_id = ?1 AND store = 'google_play' AND origin = 'adopted'
           AND build_id IS NULL AND package_name = ?2 AND track = ?3 AND version_code = ?4
           AND created_at >= (SELECT COALESCE(started_at, created_at) FROM builds WHERE id = ?5)",
    )
    .bind(&project_id)
    .bind(&result.package_name)
    .bind(oore_google_play::play_track_name(&result.track))
    .bind(result.version_code)
    .bind(build_id)
    .execute(&mut *tx)
    .await?;
    let created = insert_release(
        &mut tx,
        NewRelease {
            track: result.track.clone(),
            package_name: Some(result.package_name.clone()),
            version_name: result.version_name.clone(),
            version_code: Some(result.version_code),
            state: release_state,
            rollout_fraction,
            policy,
            environment_id: environment.map(|environment| environment.id),
            ..NewRelease::uploaded(project_id, build_id.to_string())
        },
        &ReleaseActor::System,
        Some(reason),
    )
    .await
    .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    tx.commit().await?;
    let release = finish_create(deps, created, &ReleaseActor::System).await;
    Ok(Some(release.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::releases::tests::{FakeStore, pool};
    use crate::scheduler::Scheduler;

    #[tokio::test]
    async fn a_repeated_play_report_records_one_release() {
        let pool = pool().await;
        let scheduler = Scheduler::new(16);
        let store = FakeStore::default();
        let deps = ReleaseDeps {
            pool: &pool,
            scheduler: &scheduler,
            store: &store,
        };
        let result = RunnerPublishResult {
            store: PublishStore::GooglePlay,
            track: "production".into(),
            package_name: "com.example.app".into(),
            version_code: 7,
            version_name: Some("1.0.0".into()),
            rollout_fraction: Some(0.05),
            status: "in_progress".into(),
            testflight_groups: None,
            held_for_review: false,
            release_notes: None,
            listing: None,
        };

        let first = record_play_release(deps, "b1", "pl1", &result)
            .await
            .unwrap();
        let second = record_play_release(deps, "b1", "pl1", &result)
            .await
            .unwrap();

        assert!(first.is_some());
        assert_eq!(second, None);
        let (count, next_step_at): (i64, Option<i64>) = sqlx::query_as(
            "SELECT COUNT(*), MAX(next_step_at) FROM releases WHERE build_id = 'b1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
        assert!(next_step_at.is_some(), "the rollout is scheduled");
    }

    #[tokio::test]
    async fn settings_saved_on_a_pipeline_still_drive_its_uploads() {
        let pool = pool().await;
        sqlx::raw_sql(
            "INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, created_at, updated_at) \
             VALUES ('t1', 'pl1', 'google_play', 1, \
             '{\"enabled\":true,\"service_account_secret\":\"PLAY\",\"track\":\"internal\",\"package_name\":\"com.example.app\"}', 0, 7)",
        )
        .execute(&pool)
        .await
        .unwrap();
        let (config, updated_at) = load_google_play(&pool, "pl1").await.unwrap().unwrap();
        assert!(config.enabled);
        assert_eq!(config.service_account_secret, "PLAY");
        assert_eq!(config.track, "internal");
        assert_eq!(config.package_name.as_deref(), Some("com.example.app"));
        assert_eq!(updated_at, 7);
        let planned = job_google_play(&pool, "b1", "pl1").await.unwrap().unwrap();
        assert_eq!(planned.service_account_secret, "PLAY");
        assert_eq!(planned.track, "internal");
    }

    #[tokio::test]
    async fn an_upload_the_file_names_takes_the_apps_connection() {
        let pool = pool().await;
        sqlx::raw_sql(
            "INSERT INTO project_store_connections \
               (id, project_id, store, service_account_secret, app_identifier, created_at, updated_at) \
             SELECT 'c1', project_id, 'google_play', 'PLAY_TEAM', 'com.example.app', 0, 0 \
             FROM pipelines WHERE id = 'pl1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        // The build's file asks for no upload.
        assert!(job_google_play(&pool, "b1", "pl1").await.unwrap().is_none());
        sqlx::raw_sql(
            "UPDATE builds SET config_snapshot = '{\"play_upload\":true}' WHERE id = 'b1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let config = job_google_play(&pool, "b1", "pl1").await.unwrap().unwrap();
        assert_eq!(config.service_account_secret, "PLAY_TEAM");
        assert_eq!(config.package_name.as_deref(), Some("com.example.app"));
        // Without a connection the runner says what the file is missing.
        sqlx::raw_sql("DELETE FROM project_store_connections")
            .execute(&pool)
            .await
            .unwrap();
        assert!(job_google_play(&pool, "b1", "pl1").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_missing_or_malformed_secret_fails_before_calling_google() {
        let pool = pool().await;
        let http = reqwest::Client::new();
        let missing = check_play_credentials(
            &pool,
            &http,
            "http://unused",
            "PLAY",
            None,
            Some("com.example"),
        )
        .await;
        assert!(!missing.ok);
        assert!(
            missing.message.contains("No secret named PLAY"),
            "{missing:?}"
        );

        let malformed = check_play_credentials(
            &pool,
            &http,
            "http://unused",
            "PLAY",
            Some("not json"),
            Some("com.example"),
        )
        .await;
        assert!(!malformed.ok);
        assert!(
            malformed.message.contains("service account JSON key"),
            "{malformed:?}"
        );
        assert_eq!(malformed.service_account_email, None);
    }

    /// Serves `replies` (status, body) in turn, one per connection, and
    /// returns the request lines.
    async fn mock_play(
        replies: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for (status, body) in replies {
                let Ok(Ok((mut socket, _))) =
                    tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept())
                        .await
                else {
                    break;
                };
                let mut buf = vec![0u8; 16 * 1024];
                let read = socket.read(&mut buf).await.unwrap();
                let head = String::from_utf8_lossy(&buf[..read]).to_string();
                seen.push(head.lines().next().unwrap_or_default().to_string());
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            seen
        });
        (base, server)
    }

    #[tokio::test]
    async fn the_check_opens_and_discards_an_edit() {
        let pool = pool().await;
        let (base, server) = mock_play(vec![(200, r#"{"id":"e1"}"#), (204, "")]).await;
        let http = reqwest::Client::new();
        let opened = open_and_discard_edit(&pool, &http, &base, "token", "com.example")
            .await
            .unwrap();
        assert!(opened);
        let seen = server.await.unwrap();
        assert!(seen[0].starts_with("POST /com.example/edits "), "{seen:?}");
        assert!(
            seen[1].starts_with("DELETE /com.example/edits/e1 "),
            "{seen:?}"
        );
        assert!(!seen.iter().any(|line| line.contains(":commit")));
    }

    #[tokio::test]
    async fn the_check_opens_no_edit_while_a_build_uploads_the_app() {
        let pool = pool().await;
        for sql in [
            // A pipeline set up to publish the app: the check finds the
            // upload through it, before any vitals pass has seen the app.
            "INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, created_at, updated_at) \
             VALUES ('t1', 'pl1', 'google_play', 1, '{\"track\":\"internal\",\"service_account_secret\":\"PLAY\",\"package_name\":\"com.example\"}', 0, 0)",
            "UPDATE builds SET status = 'running' WHERE id = 'b1'",
            "INSERT INTO build_logs (id, build_id, sequence, content, created_at) \
             VALUES (1, 'b1', 1, '[oore-step] {\"event\":\"start\",\"name\":\"publish-play\"}', 0)",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        // Every call is seen: only the other app's check may make any.
        let (base, server) = mock_play(vec![(200, r#"{"id":"e1"}"#), (204, "")]).await;
        let http = reqwest::Client::new();

        let opened = open_and_discard_edit(&pool, &http, &base, "token", "com.example")
            .await
            .unwrap();
        // Another app's check is not held back by this upload.
        let other = open_and_discard_edit(&pool, &http, &base, "token", "com.other")
            .await
            .unwrap();

        assert!(!opened, "the runner's edit must stay the newest");
        assert!(other);
        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].starts_with("POST /com.other/edits "), "{seen:?}");
        assert!(
            seen[1].starts_with("DELETE /com.other/edits/e1 "),
            "{seen:?}"
        );
    }
}
