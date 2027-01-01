//! Releases made outside Oore: a release staged in Play Console or a version
//! submitted in App Store Connect shows on Home next to Oore's own, with the
//! same controls.
//!
//! The sync reads every app Oore knows from its store vitals registry (the
//! apps its pipelines publish) and records each store release Oore has no
//! row for as an `adopted` release. From there an adopted release is
//! followed like any other: the rollout monitor syncs Play releases, the App
//! Store monitor follows App Store versions through review. Adopted Play
//! rollouts start without a schedule (`auto_rollout` off); attaching one
//! hands their steps to Oore.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use futures_util::{Stream, StreamExt, stream};
use oore_contract::{
    AppStoreDestination, AppStorePublishConfig, ReleaseOrigin, ReleasePolicy, ReleaseState,
    ReleaseStore, StoreSyncRequest, StoreSyncResponse,
};
use oore_google_play::{PlayApiError, PlayEdits, ReleaseStatus, TrackState};
use sqlx::{FromRow, SqlitePool};
use tracing::{error, info, warn};

use crate::AppState;
use crate::app_store_connect::{AppStoreConnect, AscApi, AscError, AscListedVersion};
use crate::app_store_publish;
use crate::extractors::AuthUser;
use crate::google_tokens;
use crate::project_rbac::{
    ProjectPermission, check_project_permission, resolve_effective_project_role,
};
use crate::release_store::{
    play_edit_lock, play_service_account, play_upload_running, release_record_lock,
};
use crate::releases::{self, NewRelease, ReleaseActor, ReleaseDeps};
use crate::store_problem::Postponed;
use crate::util::{ApiResult, forbidden, map_store_error, now_unix};

/// How often the background sync reads the stores.
const SYNC_INTERVAL: Duration = Duration::from_secs(15 * 60);
/// How long after start the first sync waits.
const FIRST_SYNC_DELAY: Duration = Duration::from_secs(60);
/// App Store versions read per app; older ones are history.
const ASC_VERSIONS: u32 = 5;
/// Apps read from the stores at once. Google allows 3,000 publishing calls a
/// minute per Cloud project and Apple about 3,500 an hour per API key; an app
/// takes three calls, or two.
const APPS_AT_ONCE: usize = 8;
/// How long one app may take when a person waits for the answer.
const APP_READ_LIMIT: Duration = Duration::from_secs(30);
/// How long it may take in the background, so that an app the store is slow
/// for is still read. A release change of the app waits for the read; from a
/// store this slow it would take longer itself.
const BACKGROUND_APP_READ_LIMIT: Duration = Duration::from_secs(2 * 60);
/// How long a store account is left alone after a 429 that does not say.
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(60);
/// The longest it is left alone, whatever the 429 says.
const MAX_RATE_LIMIT_PAUSE: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, FromRow)]
struct KnownApp {
    project_id: String,
    store: String,
    app_identifier: String,
    pipeline_id: String,
    asc_app_id: Option<String>,
}

/// A store release that is not yet a release row.
#[derive(Debug, Clone, PartialEq)]
struct Found {
    track: String,
    version_name: Option<String>,
    version_code: Option<i64>,
    state: ReleaseState,
    fraction: f64,
    reason: String,
    /// App Store only.
    asc_version_id: Option<String>,
    asc_build_id: Option<String>,
    build_number: Option<String>,
    store_status: Option<String>,
}

/// What on Play's tracks Oore should follow: every rollout, halt and draft,
/// and the newest completed release per track.
fn play_found(tracks: &[TrackState]) -> Vec<Found> {
    let mut found = Vec::new();
    for track in tracks {
        let mut newest_completed: Option<i64> = None;
        for release in &track.releases {
            let Some(code) = release.version_codes.iter().copied().max() else {
                continue;
            };
            let (state, fraction, reason) = match release.status {
                ReleaseStatus::InProgress => (
                    ReleaseState::Rolling,
                    release.user_fraction.unwrap_or(0.0),
                    "Found rolling out in Play Console",
                ),
                ReleaseStatus::Halted => (
                    ReleaseState::Halted,
                    release.user_fraction.unwrap_or(0.0),
                    "Found halted in Play Console",
                ),
                ReleaseStatus::Draft => (
                    ReleaseState::Paused,
                    0.0,
                    "Found as a draft in Play Console",
                ),
                ReleaseStatus::Completed => {
                    newest_completed = Some(newest_completed.map_or(code, |c| c.max(code)));
                    continue;
                }
            };
            found.push(Found {
                track: track.track.clone(),
                version_name: release.name.clone(),
                version_code: Some(code),
                state,
                fraction,
                reason: reason.to_string(),
                asc_version_id: None,
                asc_build_id: None,
                build_number: None,
                store_status: None,
            });
        }
        if let Some(code) = newest_completed
            && !found
                .iter()
                .any(|f| f.track == track.track && f.version_code.is_some_and(|c| c > code))
        {
            let name = track
                .releases
                .iter()
                .find(|release| release.version_codes.contains(&code))
                .and_then(|release| release.name.clone());
            found.push(Found {
                track: track.track.clone(),
                version_name: name,
                version_code: Some(code),
                state: ReleaseState::Complete,
                fraction: 1.0,
                reason: "Found live in Play Console".to_string(),
                asc_version_id: None,
                asc_build_id: None,
                build_number: None,
                store_status: None,
            });
        }
    }
    found
}

/// What in App Store Connect Oore should follow: every version on its way
/// to the store, and the newest live one.
fn app_store_found(versions: &[AscListedVersion]) -> Vec<Found> {
    let mut found = Vec::new();
    let mut live_seen = false;
    for version in versions {
        let outcome = app_store_publish::review_outcome(&version.state, &version.version_string);
        let (state, fraction, reason) = match outcome {
            None => {
                if live_seen {
                    continue;
                }
                live_seen = true;
                (
                    ReleaseState::Complete,
                    1.0,
                    "Found live on the App Store".to_string(),
                )
            }
            // History, not a release to follow.
            Some((ReleaseState::Complete | ReleaseState::Halted, _)) => continue,
            Some((state, reason)) => (state, 0.0, reason),
        };
        found.push(Found {
            track: "app_store".to_string(),
            version_name: Some(version.version_string.clone()),
            version_code: version
                .build_number
                .as_deref()
                .and_then(|number| number.split('.').next()?.parse().ok()),
            state,
            fraction,
            reason,
            asc_version_id: Some(version.id.clone()),
            asc_build_id: version.build_id.clone(),
            build_number: version.build_number.clone(),
            store_status: Some(version.state.clone()),
        });
    }
    found
}

/// Whether a release row already covers this store release.
async fn already_known(
    db: impl sqlx::SqliteExecutor<'_>,
    app: &KnownApp,
    found: &Found,
) -> sqlx::Result<bool> {
    let known: Option<i64> = if app.store == "app_store" {
        sqlx::query_scalar(
            "SELECT 1 FROM releases r
             LEFT JOIN app_store_release_links l ON l.release_id = r.id
             WHERE r.project_id = ?1 AND r.store = 'app_store' AND r.package_name = ?2
               AND r.track = 'app_store'
               AND (l.asc_version_id = ?3 OR r.version_name = ?4)
               AND r.state <> 'failed'
             LIMIT 1",
        )
        .bind(&app.project_id)
        .bind(&app.app_identifier)
        .bind(&found.asc_version_id)
        .bind(&found.version_name)
        .fetch_optional(db)
        .await?
    } else {
        // An environment may go by Oore's name for one of Play's tracks.
        let oore_track = match found.track.as_str() {
            "alpha" => "closed",
            "beta" => "open",
            track => track,
        };
        sqlx::query_scalar(
            "SELECT 1 FROM releases
             WHERE project_id = ?1 AND store = 'google_play'
               AND COALESCE(package_name, ?2) = ?2
               AND version_code >= ?3 AND track IN (?4, ?5)
             LIMIT 1",
        )
        .bind(&app.project_id)
        .bind(&app.app_identifier)
        .bind(found.version_code)
        .bind(&found.track)
        .bind(oore_track)
        .fetch_optional(db)
        .await?
    };
    Ok(known.is_some())
}

/// Records `found`, unless a release row already covers it. The caller holds
/// the project's [`release_record_lock`].
async fn adopt(deps: ReleaseDeps<'_>, app: &KnownApp, found: Found) -> anyhow::Result<bool> {
    let store: ReleaseStore = app.store.parse().map_err(anyhow::Error::msg)?;
    if already_known(deps.pool, app, &found).await? {
        return Ok(false);
    }
    let mut tx = deps.pool.begin_with("BEGIN IMMEDIATE").await?;
    // Once more, as an upload may have been recorded in between.
    if already_known(&mut *tx, app, &found).await? {
        return Ok(false);
    }
    let created = releases::insert_release(
        &mut tx,
        NewRelease {
            project_id: app.project_id.clone(),
            build_id: None,
            artifact_id: None,
            store,
            track: found.track.clone(),
            package_name: Some(app.app_identifier.clone()),
            version_name: found.version_name.clone(),
            version_code: found.version_code,
            state: found.state,
            rollout_fraction: found.fraction,
            policy: ReleasePolicy::default(),
            environment_id: None,
            promoted_from_release_id: None,
            origin: ReleaseOrigin::Adopted,
            pipeline_id: Some(app.pipeline_id.clone()),
            // Oore only steps a found rollout once someone attaches a schedule.
            auto_rollout: false,
        },
        &ReleaseActor::System,
        Some(&found.reason),
    )
    .await
    .map_err(|error| anyhow::anyhow!("failed to record a store release: {error:?}"))?;
    if store == ReleaseStore::AppStore {
        let config = serde_json::to_string(&AppStorePublishConfig {
            enabled: true,
            destination: AppStoreDestination::AppStore,
            ..AppStorePublishConfig::default()
        })?;
        // A found phased release is live too, and is followed as one.
        let stage = if matches!(
            found.state,
            ReleaseState::Complete | ReleaseState::Rolling | ReleaseState::Paused
        ) {
            "live"
        } else {
            "review"
        };
        let now = now_unix();
        sqlx::query(
            "INSERT INTO app_store_release_links (
                release_id, pipeline_id, bundle_id, version, build_number, config, stage,
                asc_app_id, asc_build_id, asc_version_id, store_status, next_poll_at,
                created_at, updated_at, remapped_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12, ?12, ?12)",
        )
        .bind(&created.release.id)
        .bind(&app.pipeline_id)
        .bind(&app.app_identifier)
        .bind(found.version_name.as_deref().unwrap_or_default())
        .bind(found.build_number.as_deref().unwrap_or_default())
        .bind(config)
        .bind(stage)
        .bind(&app.asc_app_id)
        .bind(&found.asc_build_id)
        .bind(&found.asc_version_id)
        .bind(&found.store_status)
        .bind(now)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let release = releases::finish_create(deps, created, &ReleaseActor::System).await;
    info!(
        release_id = %release.id,
        store = %release.store,
        track = %release.track,
        "adopted a release made outside Oore"
    );
    Ok(true)
}

/// Store accounts that answered 429, and when to ask them again.
static RATE_LIMITED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);

pub(crate) fn note_rate_limit(account: &str, retry_after: Option<Duration>) {
    let pause = retry_after.unwrap_or(RATE_LIMIT_PAUSE);
    let until = Instant::now() + pause.min(MAX_RATE_LIMIT_PAUSE);
    RATE_LIMITED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(account.to_string(), until);
}

/// Fails while `account` is over its rate limit, so the apps that have not
/// been read yet do not add to it.
pub(crate) fn check_rate_limit(account: &str) -> anyhow::Result<()> {
    let now = Instant::now();
    let mut limited = RATE_LIMITED.lock().unwrap_or_else(PoisonError::into_inner);
    limited.retain(|_, until| *until > now);
    if let Some(until) = limited.get(account) {
        return Err(Postponed(format!(
            "not checked, the store asked Oore to slow down; try again in {} seconds",
            (*until - now).as_secs() + 1
        ))
        .into());
    }
    Ok(())
}

async fn read_play(
    state: &AppState,
    http: &reqwest::Client,
    app: &KnownApp,
) -> anyhow::Result<Vec<Found>> {
    let (service_account, _) = play_service_account(
        &state.db,
        &state.encryption_key,
        &app.project_id,
        &app.pipeline_id,
    )
    .await?;
    let tracks = play_tracks(
        &state.db,
        http,
        &oore_google_play::play_api_base(),
        &service_account,
        &app.app_identifier,
    )
    .await?;
    Ok(play_found(&tracks))
}

async fn play_tracks(
    pool: &SqlitePool,
    http: &reqwest::Client,
    api_base: &str,
    service_account: &str,
    package: &str,
) -> anyhow::Result<Vec<TrackState>> {
    let account = oore_google_play::service_account_email(service_account)?;
    let lock = play_edit_lock(package);
    let _edit = lock.lock().await;
    let account = account.as_str();
    let read = google_tokens::with_token(
        http,
        service_account,
        oore_google_play::PUBLISHER_SCOPE,
        |token| async move {
            check_rate_limit(account)?;
            if play_upload_running(pool, package).await? {
                return Err(Postponed(
                    "not checked, a build is uploading this app to Google Play".into(),
                )
                .into());
            }
            let edits = PlayEdits::insert_at(http, api_base, api_base, &token, package).await?;
            let tracks = edits.list_tracks().await;
            if let Err(error) = edits.delete().await {
                warn!(%error, "failed to discard the Google Play read edit");
            }
            tracks
        },
    )
    .await;
    if let Err(error) = &read
        && let Some(refused) = error.downcast_ref::<PlayApiError>()
        && refused.status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        note_rate_limit(account, refused.retry_after);
    }
    read
}

/// The app's App Store Connect ID and what was found.
async fn read_app_store(
    state: &AppState,
    http: &reqwest::Client,
    app: KnownApp,
) -> anyhow::Result<(Option<String>, Vec<Found>)> {
    let creds = app_store_publish::load_credentials(state, &app.pipeline_id).await?;
    check_rate_limit(&creds.key_id)?;
    let failed = |error: AscError| {
        if error.is_rate_limited() {
            note_rate_limit(&creds.key_id, None);
        }
        anyhow::Error::new(error)
    };
    let asc = AppStoreConnect::new(http, &creds, &state.db);
    let app_id = match app.asc_app_id.clone() {
        Some(id) => id,
        None => asc
            .find_app_id(&app.app_identifier)
            .await
            .map_err(failed)?
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no App Store Connect app has bundle ID {}",
                    app.app_identifier
                )
            })?,
    };
    let versions = asc
        .list_versions(&app_id, ASC_VERSIONS)
        .await
        .map_err(failed)?;
    let mut found = app_store_found(&versions);
    // A live version may still be in its phased release. Read it once, when
    // the version is new to Oore, so that it is not recorded as out to all.
    for live in &mut found {
        let Some(version_id) = &live.asc_version_id else {
            continue;
        };
        if live.state != ReleaseState::Complete || already_known(&state.db, &app, live).await? {
            continue;
        }
        let phased = asc.phased_release(version_id).await.map_err(failed)?;
        let (state, fraction, reason) = app_store_publish::live_outcome(
            phased.as_ref().map(|phased| phased.state.as_str()),
            phased.as_ref().and_then(|phased| phased.current_day_number),
        );
        if state != ReleaseState::Complete {
            live.state = state;
            live.fraction = fraction;
            live.reason = format!("Found live on the App Store. {reason}");
        }
    }
    Ok((Some(app_id), found))
}

/// Runs `read` for a few `apps` at a time, each within `limit`, and
/// yields the answers as they come in with the app and its place in the list.
///
/// Each read is a task of its own. As plain futures they would stand still
/// while the caller handles an answer, and one that stands still with a
/// database connection keeps the caller from getting its own.
fn read_apps<T: Send + 'static, F: Future<Output = anyhow::Result<T>> + Send + 'static>(
    apps: Vec<KnownApp>,
    limit: Duration,
    read: impl Fn(KnownApp) -> F,
) -> impl Stream<Item = (usize, KnownApp, anyhow::Result<T>)> {
    stream::iter(apps.into_iter().enumerate())
        .map(move |(place, app)| {
            let task = tokio::spawn(tokio::time::timeout(limit, read(app.clone())));
            async move {
                let answer = match task.await {
                    Ok(Ok(answer)) => answer,
                    Ok(Err(_)) => Err(anyhow::anyhow!(
                        "the store did not answer within {} seconds",
                        limit.as_secs()
                    )),
                    Err(error) => Err(error.into()),
                };
                (place, app, answer)
            }
        })
        .buffer_unordered(APPS_AT_ONCE)
}

/// Keeps why an app's releases could not be read, so the app can say so. A
/// read that was only put off says nothing about the account.
async fn note_sync(state: &AppState, app: &KnownApp, error: Option<&anyhow::Error>) {
    if error.is_some_and(|error| error.is::<Postponed>()) {
        return;
    }
    let problem = match error {
        None => None,
        Some(error) => {
            let (name, account) = if app.store == "app_store" {
                let key = app_store_publish::load_credentials(state, &app.pipeline_id).await;
                ("App Store Connect", key.ok().map(|key| key.key_id))
            } else {
                (
                    "Google Play",
                    crate::release_store::play_account(state, &app.project_id, &app.pipeline_id)
                        .await,
                )
            };
            serde_json::to_string(&crate::store_problem::explain(name, account, error)).ok()
        }
    };
    let changed = sqlx::query(
        "UPDATE store_app_vitals SET sync_problem = ?1 \
         WHERE project_id = ?2 AND store = ?3 AND app_identifier = ?4 AND sync_problem IS NOT ?1",
    )
    .bind(problem)
    .bind(&app.project_id)
    .bind(&app.store)
    .bind(&app.app_identifier)
    .execute(&state.db)
    .await;
    match changed {
        Ok(done) if done.rows_affected() > 0 => state.events.store_changed(&app.project_id, false),
        Ok(_) => {}
        Err(error) => warn!(%error, "failed to keep a store sync result"),
    }
}

/// Reads the stores for the known apps, of one project or all, and adopts
/// the releases Oore has no row for.
pub(crate) async fn sync(
    state: &Arc<AppState>,
    http: &reqwest::Client,
    project_ids: Option<&[String]>,
) -> anyhow::Result<StoreSyncResponse> {
    // Pick up apps set up since the last vitals pass, so a release made
    // outside Oore shows before Oore has released the app itself.
    if let Err(error) = crate::store_vitals::discover_apps(&state.db).await {
        warn!(
            ?error,
            "failed to discover store apps before the store sync"
        );
    }
    let apps: Vec<KnownApp> = sqlx::query_as(
        "SELECT project_id, store, app_identifier, pipeline_id, asc_app_id FROM store_app_vitals
         ORDER BY project_id, store, app_identifier",
    )
    .fetch_all(&state.db)
    .await?;
    let apps: Vec<KnownApp> = apps
        .into_iter()
        .filter(|app| project_ids.is_none_or(|ids| ids.contains(&app.project_id)))
        .collect();
    let deps = ReleaseDeps::from(&**state);
    let limit = if project_ids.is_some() {
        APP_READ_LIMIT
    } else {
        BACKGROUND_APP_READ_LIMIT
    };
    let mut response = StoreSyncResponse {
        apps: apps.len() as i64,
        ..StoreSyncResponse::default()
    };
    let mut errors = Vec::new();
    let read = |app: KnownApp| {
        let (state, http) = (Arc::clone(state), http.clone());
        async move {
            if app.store == "app_store" {
                read_app_store(&state, &http, app).await
            } else {
                Ok((None, read_play(&state, &http, &app).await?))
            }
        }
    };
    let mut reads = std::pin::pin!(read_apps(apps, limit, read));
    while let Some((place, mut app, read)) = reads.next().await {
        let name = format!("{} ({})", app.app_identifier, app.store);
        let mut failed = |error: anyhow::Error| errors.push((place, format!("{name}: {error:#}")));
        note_sync(state, &app, read.as_ref().err()).await;
        let found = match read {
            Ok((asc_app_id, found)) => {
                app.asc_app_id = asc_app_id;
                found
            }
            Err(error) => {
                failed(error);
                continue;
            }
        };
        if found.is_empty() {
            continue;
        }
        let record_lock = release_record_lock(&app.project_id, &app.store);
        let _recording = record_lock.lock().await;
        for found in found {
            match adopt(deps, &app, found).await {
                Ok(adopted) => response.adopted += i64::from(adopted),
                Err(error) => failed(error),
            }
        }
    }
    // The answers came in any order; the list reads by app as it always did.
    errors.sort_by_key(|(place, _)| *place);
    response.errors = errors.into_iter().map(|(_, message)| message).collect();
    Ok(response)
}

/// `POST /v1/releases/store-sync`: read the stores now. Maintainers of a
/// project may sync it; instance admins may sync every project.
pub async fn sync_store_releases(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(request): Json<StoreSyncRequest>,
) -> ApiResult<StoreSyncResponse> {
    let allowed = may_sync(&state, &auth, request.project_id.as_deref())
        .await
        .map_err(map_store_error("Failed to sync store releases"))?;
    if allowed.is_empty() {
        return Err(forbidden(
            "forbidden",
            "You can't manage releases in that project",
        ));
    }
    // On its own task: a client that hangs up must not leave edits open on
    // Google Play or an adoption half announced.
    tokio::spawn(async move {
        sync(
            &state,
            &app_store_publish::app_store_http_client(),
            Some(&allowed),
        )
        .await
    })
    .await
    .map_err(anyhow::Error::from)
    .flatten()
    .map(Json)
    .map_err(map_store_error("Failed to sync store releases"))
}

/// The apps, or the one app, whose releases the person may change.
async fn may_sync(
    state: &AppState,
    auth: &AuthUser,
    project_id: Option<&str>,
) -> sqlx::Result<Vec<String>> {
    let project_ids: Vec<String> = match project_id {
        Some(project_id) => vec![project_id.to_string()],
        None => {
            sqlx::query_scalar("SELECT id FROM projects")
                .fetch_all(&state.db)
                .await?
        }
    };
    let mut allowed = Vec::new();
    for project_id in project_ids {
        let role = resolve_effective_project_role(
            &state.db,
            &auth.0.user_id,
            &auth.0.role,
            &project_id,
            &auth.0.auth_source,
        )
        .await;
        if role.is_ok_and(|role| check_project_permission(&role, ProjectPermission::ManageReleases))
        {
            allowed.push(project_id);
        }
    }
    Ok(allowed)
}

/// Reads the store releases the person may change, without waiting for them.
pub(crate) fn sync_soon(state: Arc<AppState>, auth: AuthUser, project_id: Option<String>) {
    // With the request's token, or its limit to chosen apps would not hold
    // in a task of its own.
    tokio::spawn(crate::session::keep_request_scope(async move {
        let read = async {
            let allowed = may_sync(&state, &auth, project_id.as_deref()).await?;
            if !allowed.is_empty() {
                let http = app_store_publish::app_store_http_client();
                sync(&state, &http, Some(&allowed)).await?;
            }
            anyhow::Ok(())
        };
        if let Err(error) = read.await {
            error!(%error, "store sync failed");
        }
    }));
}

pub fn start_store_sync(state: Arc<AppState>) {
    tokio::spawn(async move {
        let http = app_store_publish::app_store_http_client();
        // The first read soon after start, so an upgrade or restart shows
        // store releases within a minute instead of a full interval.
        tokio::time::sleep(FIRST_SYNC_DELAY).await;
        loop {
            match sync(&state, &http, None).await {
                Ok(response) if response.adopted > 0 || !response.errors.is_empty() => {
                    info!(
                        apps = response.apps,
                        adopted = response.adopted,
                        errors = response.errors.len(),
                        "store sync finished"
                    );
                }
                Ok(_) => {}
                Err(error) => error!(%error, "store sync failed"),
            }
            tokio::time::sleep(SYNC_INTERVAL).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use oore_google_play::TrackRelease;

    fn release(codes: &[i64], status: ReleaseStatus, fraction: Option<f64>) -> TrackRelease {
        TrackRelease {
            name: Some(format!("v{}", codes[0])),
            version_codes: codes.to_vec(),
            status,
            user_fraction: fraction,
            release_notes: Vec::new(),
            in_app_update_priority: None,
        }
    }

    #[test]
    fn play_adopts_rollouts_and_the_newest_completed_release() {
        let tracks = vec![TrackState {
            track: "production".into(),
            releases: vec![
                release(&[40], ReleaseStatus::Completed, None),
                release(&[42], ReleaseStatus::InProgress, Some(0.2)),
            ],
        }];
        let found = play_found(&tracks);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].state, ReleaseState::Rolling);
        assert_eq!(found[0].version_code, Some(42));
        assert!((found[0].fraction - 0.2).abs() < 1e-9);

        let tracks = vec![TrackState {
            track: "internal".into(),
            releases: vec![
                release(&[30], ReleaseStatus::Completed, None),
                release(&[31], ReleaseStatus::Completed, None),
            ],
        }];
        let found = play_found(&tracks);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].state, ReleaseState::Complete);
        assert_eq!(found[0].version_code, Some(31));
    }

    #[test]
    fn app_store_adopts_versions_in_flight_and_the_newest_live_one() {
        let version = |id: &str, version: &str, state: &str| AscListedVersion {
            id: id.into(),
            version_string: version.into(),
            state: state.into(),
            build_number: Some("12".into()),
            build_id: Some(format!("b-{id}")),
        };
        let found = app_store_found(&[
            version("v3", "1.3.0", "WAITING_FOR_REVIEW"),
            version("v2", "1.2.0", "READY_FOR_SALE"),
            version("v1", "1.1.0", "READY_FOR_SALE"),
            version("v0", "1.0.0", "REPLACED_WITH_NEW_VERSION"),
        ]);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].state, ReleaseState::InReview);
        assert_eq!(found[1].state, ReleaseState::Complete);
        assert_eq!(found[1].version_name.as_deref(), Some("1.2.0"));
        assert_eq!(found[1].version_code, Some(12));
    }
}

#[cfg(test)]
pub(crate) mod record_tests {
    use super::*;
    use crate::releases::tests::{FakeStore, pool};
    use crate::scheduler::Scheduler;

    /// Records version code 120 found completed on Play's `track`, as a check
    /// does once it has read the store.
    pub(crate) async fn find(pool: &SqlitePool, track: &str) -> bool {
        let app = KnownApp {
            project_id: "p1".into(),
            store: "google_play".into(),
            app_identifier: "com.example.app".into(),
            pipeline_id: "pl1".into(),
            asc_app_id: None,
        };
        let found = Found {
            track: track.into(),
            version_name: None,
            version_code: Some(120),
            state: ReleaseState::Complete,
            fraction: 1.0,
            reason: "Found live in Play Console".into(),
            asc_version_id: None,
            asc_build_id: None,
            build_number: None,
            store_status: None,
        };
        let (scheduler, store) = (Scheduler::new(16), FakeStore::default());
        let deps = ReleaseDeps {
            pool,
            scheduler: &scheduler,
            store: &store,
        };
        let lock = release_record_lock("p1", "google_play");
        let _recording = lock.lock().await;
        adopt(deps, &app, found).await.unwrap()
    }

    #[tokio::test]
    async fn an_upload_found_before_its_report_becomes_one_release() {
        let pool = pool().await;
        let (scheduler, store) = (Scheduler::new(16), FakeStore::default());
        let deps = ReleaseDeps {
            pool: &pool,
            scheduler: &scheduler,
            store: &store,
        };
        let result = oore_contract::RunnerPublishResult {
            store: oore_contract::PublishStore::GooglePlay,
            track: "alpha".into(),
            package_name: "com.example.app".into(),
            version_code: 120,
            version_name: None,
            rollout_fraction: Some(1.0),
            status: "completed".into(),
            testflight_groups: None,
            held_for_review: false,
            release_notes: None,
            listing: None,
        };
        assert!(find(&pool, "alpha").await);
        let id = crate::pipeline_publish::record_play_release(deps, "b1", "pl1", &result)
            .await
            .unwrap();
        assert!(!find(&pool, "alpha").await);
        let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, origin FROM releases")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(rows, [(id.unwrap(), "oore".to_string())]);
    }
}

#[cfg(test)]
mod read_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::google_tokens::tests::{Google, service_account};

    async fn pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'android', 0, 0)",
            "INSERT INTO store_app_vitals (project_id, store, app_identifier, pipeline_id) \
             VALUES ('p1', 'google_play', 'com.shop', 'pl1')",
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
             queued_at, created_at, updated_at) VALUES \
             ('b1', 'p1', 'pl1', 1, 'running', 'manual', 0, 0, 0)",
        ])
        .await
    }

    async fn log(pool: &SqlitePool, sequence: i64, content: &str) {
        sqlx::query(
            "INSERT INTO build_logs (id, build_id, sequence, content, created_at) \
             VALUES (?1, 'b1', ?1, ?2, 0)",
        )
        .bind(sequence)
        .bind(content)
        .execute(pool)
        .await
        .unwrap();
    }

    fn app(name: usize) -> KnownApp {
        KnownApp {
            project_id: "p1".into(),
            store: "google_play".into(),
            app_identifier: format!("com.app{name}"),
            pipeline_id: "pl1".into(),
            asc_app_id: None,
        }
    }

    #[tokio::test]
    async fn a_turned_down_token_is_replaced_once() {
        let (google, base) = Google::start().await;
        let (pool, http) = (pool().await, reqwest::Client::new());
        let key = service_account(&base, "revoked@example.com");
        let read = || play_tracks(&pool, &http, &base, &key, "com.revoked");
        read().await.unwrap();
        google.revoke_tokens();
        read().await.unwrap();
        read().await.unwrap();
        assert_eq!(google.minted.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn two_reads_of_one_package_never_share_its_edit() {
        let (google, base) = Google::start().await;
        let (pool, http) = (pool().await, reqwest::Client::new());
        let key = service_account(&base, "twice@example.com");
        let read = || play_tracks(&pool, &http, &base, &key, "com.twice");
        let (a, b) = tokio::join!(read(), read());
        a.unwrap();
        b.unwrap();
        let calls = google.calls();
        let methods: Vec<&str> = calls.iter().filter_map(|c| c.split(' ').next()).collect();
        assert_eq!(methods, ["POST", "GET", "DELETE", "POST", "GET", "DELETE"]);
    }

    #[tokio::test]
    async fn a_read_waits_for_a_release_change_of_the_package() {
        let (google, base) = Google::start().await;
        let (pool, http) = (pool().await, reqwest::Client::new());
        let key = service_account(&base, "waits@example.com");
        let lock = play_edit_lock("com.waits");
        let release = lock.lock().await;
        let waiting = play_tracks(&pool, &http, &base, &key, "com.waits");
        let other = play_tracks(&pool, &http, &base, &key, "com.other");
        let mut waiting = std::pin::pin!(waiting);
        tokio::select! {
            biased;
            _ = &mut waiting => panic!("read during a release change"),
            read = other => { read.unwrap(); }
        }
        assert!(google.calls().iter().all(|call| call.contains("com.other")));
        drop(release);
        waiting.await.unwrap();
    }

    #[tokio::test]
    async fn an_app_a_build_is_uploading_is_left_alone() {
        let (google, base) = Google::start().await;
        let (pool, http) = (pool().await, reqwest::Client::new());
        let key = service_account(&base, "upload@example.com");
        let read = || play_tracks(&pool, &http, &base, &key, "com.shop");
        log(&pool, 1, r#"[oore-step] {"event":"start","name":"build"}"#).await;
        read().await.unwrap();
        log(
            &pool,
            2,
            r#"[oore-step] {"event":"start","name":"publish-play"}"#,
        )
        .await;
        let before = google.calls().len();
        let error = read().await.unwrap_err();
        assert!(error.to_string().contains("uploading"), "{error}");
        assert_eq!(google.calls().len(), before);
        // Uploaded, but not yet reported: the report comes before the end.
        log(&pool, 3, "[oore-publish] Uploaded app.aab as versionCode 7").await;
        read().await.unwrap_err();
        log(
            &pool,
            4,
            r#"[oore-step] {"event":"end","name":"publish-play","status":"succeeded"}"#,
        )
        .await;
        read().await.unwrap();
    }

    #[tokio::test]
    async fn only_the_app_being_uploaded_is_left_alone() {
        let pool = pool().await;
        for sql in [
            "INSERT INTO store_app_vitals (project_id, store, app_identifier, pipeline_id) \
             VALUES ('p1', 'google_play', 'com.shop.lite', 'pl1')",
            "INSERT INTO pipeline_publish_targets (id, pipeline_id, store, enabled, config, created_at, updated_at) \
             VALUES ('t1', 'pl1', 'google_play', 1, '{\"track\":\"internal\",\"service_account_secret\":\"PLAY\",\"package_name\":\"com.shop\"}', 0, 0)",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        log(
            &pool,
            1,
            r#"[oore-step] {"event":"start","name":"publish-play"}"#,
        )
        .await;
        assert!(play_upload_running(&pool, "com.shop").await.unwrap());
        assert!(!play_upload_running(&pool, "com.shop.lite").await.unwrap());

        // Without a package in its settings it might be either.
        sqlx::query("UPDATE pipeline_publish_targets SET config = '{\"track\":\"internal\",\"service_account_secret\":\"PLAY\"}'")
            .execute(&pool)
            .await
            .unwrap();
        assert!(play_upload_running(&pool, "com.shop.lite").await.unwrap());
    }

    #[tokio::test]
    async fn a_rate_limit_stops_the_reads_that_have_not_started() {
        let (google, base) = Google::start().await;
        let (pool, http) = (pool().await, reqwest::Client::new());
        google.limited.store(true, Ordering::SeqCst);
        let key = service_account(&base, "limited@example.com");
        let read = |package| play_tracks(&pool, &http, &base, &key, package);
        let first = read("com.limited1").await.unwrap_err();
        assert!(first.to_string().contains("429"), "{first}");
        let second = read("com.limited2").await.unwrap_err();
        assert!(second.to_string().contains("slow down"), "{second}");
        // Google asked for a minute, so not even the first call was repeated.
        assert_eq!(google.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_slow_app_holds_back_none_of_the_others() {
        let running = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let others_read = Arc::new(tokio::sync::Notify::new());
        let apps: Vec<KnownApp> = (0..30).map(app).collect();
        let mut reads = std::pin::pin!(read_apps(apps, APP_READ_LIMIT, |app| {
            let (running, others_read) = (Arc::clone(&running), Arc::clone(&others_read));
            async move {
                let (now, most) = &*running;
                most.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                if app.app_identifier == "com.app0" {
                    others_read.notified().await;
                } else {
                    tokio::task::yield_now().await;
                }
                now.fetch_sub(1, Ordering::SeqCst);
                anyhow::Ok(())
            }
        }));
        let mut order = Vec::new();
        while let Some((place, app, read)) = reads.next().await {
            read.unwrap();
            assert_eq!(app.app_identifier, format!("com.app{place}"));
            order.push(place);
            if order.len() == 29 {
                others_read.notify_one();
            }
        }
        assert_eq!(order.pop(), Some(0));
        assert_eq!(order.len(), 29);
        assert!(running.1.load(Ordering::SeqCst) <= APPS_AT_ONCE);
    }

    #[tokio::test]
    async fn reads_go_on_while_an_answer_is_recorded() {
        // One database connection, as when the others are busy.
        let connection = Arc::new(tokio::sync::Semaphore::new(1));
        let apps: Vec<KnownApp> = (0..3).map(app).collect();
        let mut reads = std::pin::pin!(read_apps(apps, APP_READ_LIMIT, |app| {
            let connection = Arc::clone(&connection);
            async move {
                if app.app_identifier != "com.app0" {
                    let _connection = connection.acquire().await?;
                    tokio::task::yield_now().await;
                }
                anyhow::Ok(())
            }
        }));
        while let Some((_, _, read)) = reads.next().await {
            read.unwrap();
            // Waits forever if a read holds it and stands still.
            let recording = tokio::time::timeout(Duration::from_secs(20), connection.acquire());
            drop(recording.await.expect("the reads stood still").unwrap());
        }
    }
}
