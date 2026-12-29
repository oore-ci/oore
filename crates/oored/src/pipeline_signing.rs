use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use oore_contract::{
    AndroidSigningBuildType, RunnerAndroidSigningProfile, RunnerAndroidSigningResponse,
};
use sqlx::{Row, SqlitePool};

use crate::AppState;
use crate::crypto;
use crate::runners::{RunnerAuth, require_active_job_signing_grant};
use crate::util::{ApiFailure, ApiResult, log_internal_err, map_store_error};

fn build_type_str(build_type: AndroidSigningBuildType) -> &'static str {
    match build_type {
        AndroidSigningBuildType::Debug => "debug",
        AndroidSigningBuildType::Release => "release",
    }
}

fn row_to_runner_profile(
    row: Option<&sqlx::sqlite::SqliteRow>,
    key: &[u8],
    build_type: AndroidSigningBuildType,
) -> anyhow::Result<Option<RunnerAndroidSigningProfile>> {
    let Some(row) = row else {
        return Ok(None);
    };
    if row.get::<i32, _>("enabled") == 0 {
        return Ok(None);
    }
    if row.get::<Option<String>, _>("identity_id").is_some() {
        // Served from the signing library by the caller.
        return Ok(None);
    }

    let keystore_filename: Option<String> = row.get("keystore_filename");
    let keystore_encrypted: Option<String> = row.get("keystore_encrypted");
    let store_password_encrypted: Option<String> = row.get("store_password_encrypted");
    let key_alias_encrypted: Option<String> = row.get("key_alias_encrypted");
    let key_password_encrypted: Option<String> = row.get("key_password_encrypted");

    let keystore_filename = keystore_filename.ok_or_else(|| {
        anyhow::anyhow!(
            "android signing profile '{}' is enabled but keystore filename is missing",
            build_type_str(build_type)
        )
    })?;
    let keystore_base64 = crypto::decrypt_opt(keystore_encrypted.as_deref(), key)?
        .ok_or_else(|| anyhow::anyhow!("missing keystore"))?;
    let store_password = crypto::decrypt_opt(store_password_encrypted.as_deref(), key)?
        .ok_or_else(|| anyhow::anyhow!("missing store password"))?;
    let key_alias = crypto::decrypt_opt(key_alias_encrypted.as_deref(), key)?
        .ok_or_else(|| anyhow::anyhow!("missing key alias"))?;
    let key_password = crypto::decrypt_opt(key_password_encrypted.as_deref(), key)?
        .ok_or_else(|| anyhow::anyhow!("missing key password"))?;

    Ok(Some(RunnerAndroidSigningProfile {
        build_type,
        enabled: true,
        keystore_filename,
        keystore_base64,
        store_password,
        key_alias,
        key_password,
    }))
}

async fn load_profile_rows(
    pool: &SqlitePool,
    pipeline_id: &str,
) -> anyhow::Result<(
    Option<sqlx::sqlite::SqliteRow>,
    Option<sqlx::sqlite::SqliteRow>,
)> {
    let rows = sqlx::query(
        "SELECT * FROM pipeline_android_signing_profiles WHERE pipeline_id = ?1 ORDER BY build_type ASC",
    )
    .bind(pipeline_id)
    .fetch_all(pool)
    .await?;

    let mut debug = None;
    let mut release = None;
    for row in rows {
        let build_type: String = row.get("build_type");
        match build_type.as_str() {
            "debug" => debug = Some(row),
            "release" => release = Some(row),
            _ => {}
        }
    }
    Ok((debug, release))
}

pub async fn get_job_android_signing(
    State(state): State<Arc<AppState>>,
    Path((runner_id, job_id)): Path<(String, String)>,
    runner_auth: RunnerAuth,
    headers: HeaderMap,
) -> ApiResult<RunnerAndroidSigningResponse> {
    runner_auth.require(&runner_id)?;

    let pool = state.db.clone();

    let pipeline_id =
        require_active_job_signing_grant(&pool, &job_id, &runner_id, &headers).await?;
    job_android_signing(&pool, &state.encryption_key, &pipeline_id, &job_id)
        .await
        .map(Json)
}

/// The Android signing a build of `pipeline_id` gets. Per build type: the
/// identity the pipeline picks, else its own files; the release profile of
/// a workflow that names an identity replaces both.
pub(crate) async fn job_android_signing(
    pool: &SqlitePool,
    encryption_key: &[u8],
    pipeline_id: &str,
    job_id: &str,
) -> Result<RunnerAndroidSigningResponse, ApiFailure> {
    let (debug_row, release_row) = load_profile_rows(pool, pipeline_id)
        .await
        .map_err(map_store_error("Failed to load build signing settings"))?;

    let debug = row_to_runner_profile(
        debug_row.as_ref(),
        encryption_key,
        AndroidSigningBuildType::Debug,
    )
    .map_err(log_internal_err(
        "decryption_error",
        "Failed to load debug signing profile",
    ))?;
    let release = row_to_runner_profile(
        release_row.as_ref(),
        encryption_key,
        AndroidSigningBuildType::Release,
    )
    .map_err(log_internal_err(
        "decryption_error",
        "Failed to load release signing profile",
    ))?;

    // A build type that picks a library identity signs with it.
    let mut profiles = [debug, release];
    for (slot, row, build_type) in [
        (0, debug_row.as_ref(), AndroidSigningBuildType::Debug),
        (1, release_row.as_ref(), AndroidSigningBuildType::Release),
    ] {
        let Some(row) = row.filter(|row| row.get::<i32, _>("enabled") != 0) else {
            continue;
        };
        if let Some(identity_id) = row.get::<Option<String>, _>("identity_id") {
            profiles[slot] = Some(
                crate::signing_identities::pipeline_android_profile(
                    pool,
                    encryption_key,
                    &identity_id,
                    build_type,
                )
                .await?,
            );
        }
    }
    let [debug, release] = profiles;

    // A workflow that names an identity signs release builds with it.
    let release =
        match crate::signing_identities::job_android_release_profile(pool, encryption_key, job_id)
            .await?
        {
            Some(profile) => Some(profile),
            None => release,
        };

    Ok(RunnerAndroidSigningResponse { debug, release })
}
