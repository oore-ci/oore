//! Device installation links for Android APK and signed iOS ad-hoc artifacts.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use oore_contract::{ArtifactInstallLinkResponse, ArtifactInstallPlatform};
use serde_json::Value;
use sqlx::{Row, SqlitePool};
use tracing::info;
use url::Url;

use crate::AppState;
use crate::artifact_tokens::{
    ValidatedDownloadToken, create_download_token, validate_download_token,
};
use crate::extractors::AuthUser;
use crate::instance_settings::{
    load_effective_external_access_network_settings, load_warpgate_install_ticket,
};
use crate::util::{
    ApiFailure, ApiResult, api_err, log_internal_err, map_store_error, not_found, now_unix,
    unauthorized,
};

const INSTALL_TOKEN_TTL_SECS: i64 = 60 * 60;
const ONE_TIME_INSTALL_TTL_SECS: i64 = 10 * 60;

struct InstallArtifact {
    id: String,
    artifact_type: String,
    metadata: Value,
    expires_at: Option<i64>,
    project_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct IosManifestMetadata {
    bundle_identifier: String,
    display_name: String,
    version: String,
    build_number: String,
}

async fn load_install_artifact(
    pool: &SqlitePool,
    artifact_id: &str,
) -> Result<InstallArtifact, ApiFailure> {
    let row = sqlx::query(
        "SELECT a.id, a.artifact_type, a.metadata, a.expires_at, b.project_id \
         FROM artifacts a \
         JOIN builds b ON b.id = a.build_id \
         WHERE a.id = ?1 AND a.state = 'available'",
    )
    .bind(artifact_id)
    .fetch_optional(pool)
    .await
    .map_err(map_store_error("Failed to load artifact"))?
    .ok_or_else(|| not_found("not_found", "Artifact not found"))?;

    let metadata_raw: String = row.get("metadata");
    Ok(InstallArtifact {
        id: row.get("id"),
        artifact_type: row.get("artifact_type"),
        metadata: serde_json::from_str(&metadata_raw).unwrap_or_default(),
        expires_at: row.get("expires_at"),
        project_id: row.get("project_id"),
    })
}

fn required_metadata_string(object: &Value, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn parse_ios_manifest_metadata(metadata: &Value) -> Result<IosManifestMetadata, &'static str> {
    let signing = metadata
        .get("ios_signing")
        .ok_or("Signed iOS metadata is missing")?;
    let export_method = required_metadata_string(signing, "effective_export_method")
        .ok_or("iOS export method is missing")?;
    if matches!(export_method.as_str(), "app-store-connect" | "app-store") {
        return Err("This IPA was exported for App Store Connect; install it through TestFlight");
    }
    if !matches!(export_method.as_str(), "ad-hoc" | "release-testing") {
        return Err("The IPA was not exported for ad-hoc device installation");
    }

    let app = metadata
        .get("ios_app")
        .ok_or("App identity metadata is missing; rebuild this IPA with the current runner")?;
    let bundle_identifier = required_metadata_string(app, "bundle_identifier")
        .ok_or("iOS bundle identifier is missing")?;
    let display_name =
        required_metadata_string(app, "display_name").ok_or("iOS app name is missing")?;
    let version = required_metadata_string(app, "version").ok_or("iOS app version is missing")?;
    let build_number =
        required_metadata_string(app, "build_number").ok_or("iOS build number is missing")?;

    let profile_matches = signing
        .get("bundle_ids")
        .and_then(Value::as_array)
        .is_some_and(|bundle_ids| {
            bundle_ids
                .iter()
                .filter_map(Value::as_str)
                .any(|value| value == bundle_identifier)
        });
    if !profile_matches {
        return Err("The app bundle identifier is not covered by the signing profiles");
    }

    Ok(IosManifestMetadata {
        bundle_identifier,
        display_name,
        version,
        build_number,
    })
}

fn ios_manifest(metadata: &IosManifestMetadata, download_url: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "https://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>items</key>
  <array>
    <dict>
      <key>assets</key>
      <array>
        <dict>
          <key>kind</key>
          <string>software-package</string>
          <key>url</key>
          <string>{}</string>
        </dict>
      </array>
      <key>metadata</key>
      <dict>
        <key>bundle-identifier</key>
        <string>{}</string>
        <key>bundle-version</key>
        <string>{}</string>
        <key>kind</key>
        <string>software</string>
        <key>subtitle</key>
        <string>Version {} ({})</string>
        <key>title</key>
        <string>{}</string>
      </dict>
    </dict>
  </array>
</dict>
</plist>
"#,
        crate::util::html_escape(download_url),
        crate::util::html_escape(&metadata.bundle_identifier),
        crate::util::html_escape(&metadata.build_number),
        crate::util::html_escape(&metadata.version),
        crate::util::html_escape(&metadata.build_number),
        crate::util::html_escape(&metadata.display_name),
    )
}

fn public_base_url(
    public_url: Option<&str>,
    require_https: bool,
) -> Result<Option<Url>, ApiFailure> {
    if public_url.is_none() && !require_https {
        return Ok(None);
    }
    let raw = public_url.ok_or_else(|| {
        api_err(
            StatusCode::PRECONDITION_FAILED,
            "external_access_required",
            "Configure an Artifact delivery URL or External Access public URL before installing artifacts on a device",
        )
    })?;
    let parsed = Url::parse(raw).map_err(|_| {
        api_err(
            StatusCode::PRECONDITION_FAILED,
            "external_access_invalid",
            "The configured External Access public URL is invalid",
        )
    })?;
    if require_https && parsed.scheme() != "https" {
        return Err(api_err(
            StatusCode::PRECONDITION_FAILED,
            "ios_install_requires_https",
            "iOS over-the-air installation requires an HTTPS public URL",
        ));
    }
    Ok(Some(parsed))
}

async fn artifact_delivery_base_url(
    pool: &SqlitePool,
    require_https: bool,
) -> Result<Option<Url>, ApiFailure> {
    let settings = load_effective_external_access_network_settings(pool)
        .await
        .map_err(map_store_error("Failed to load artifact delivery settings"))?;
    public_base_url(
        settings
            .artifact_delivery_url
            .as_deref()
            .or(settings.public_url.as_deref()),
        require_https,
    )
}

fn public_endpoint(base: &Option<Url>, path: &str, warpgate_ticket: Option<&str>) -> String {
    let Some(base) = base else {
        return format!("/{}", path.trim_start_matches('/'));
    };
    let mut endpoint = base.clone();
    endpoint.set_path(&format!("/{}", path.trim_start_matches('/')));
    endpoint.set_query(None);
    endpoint.set_fragment(None);
    if let Some(ticket) = warpgate_ticket {
        endpoint
            .query_pairs_mut()
            .append_pair("warpgate-ticket", ticket);
    }
    endpoint.into()
}

#[test]
fn local_apk_links_work_without_weakening_ios_delivery_requirements() {
    let local = public_base_url(None, false).unwrap();
    assert_eq!(
        public_endpoint(&local, "install/artifact/token", None),
        "/install/artifact/token"
    );
    assert!(public_base_url(None, true).is_err());
    assert!(public_base_url(Some("http://example.com"), true).is_err());
    let remote = public_base_url(Some("https://example.com/old?query=1"), true).unwrap();
    assert_eq!(
        public_endpoint(&remote, "install/ios/token/manifest.plist", Some("ticket")),
        "https://example.com/install/ios/token/manifest.plist?warpgate-ticket=ticket"
    );
}

/// The device platform an artifact installs on. Only APKs and signed ad-hoc
/// IPAs install on a device; App Bundles (`aab`) only go to Google Play.
fn install_platform(
    artifact_type: &str,
    metadata: &Value,
) -> Result<ArtifactInstallPlatform, ApiFailure> {
    match artifact_type {
        "apk" => Ok(ArtifactInstallPlatform::Android),
        "ipa" => {
            parse_ios_manifest_metadata(metadata).map_err(|message| {
                api_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "ios_artifact_not_installable",
                    message,
                )
            })?;
            Ok(ArtifactInstallPlatform::Ios)
        }
        _ => Err(api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "artifact_not_installable",
            "Only APK and signed ad-hoc IPA artifacts can be installed on a device",
        )),
    }
}

#[test]
fn app_bundles_and_other_non_device_artifacts_are_not_installable() {
    let empty = Value::Object(Default::default());
    std::assert_matches!(
        install_platform("apk", &empty),
        Ok(ArtifactInstallPlatform::Android)
    );
    for artifact_type in ["aab", "app", "generic"] {
        let (status, Json(error)) = install_platform(artifact_type, &empty).unwrap_err();
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error.code, "artifact_not_installable");
    }
}

/// `POST /v1/artifacts/{artifact_id}/install-link` — create a device install session.
/// A device install link for `artifact`, on a fresh download token made for
/// `purpose`. Returns the link, the token's id and its prefix.
async fn mint_install_link(
    state: &AppState,
    artifact: &InstallArtifact,
    user_id: &str,
    purpose: &str,
    share: Option<&ValidatedDownloadToken>,
) -> Result<(ArtifactInstallLinkResponse, String, String), ApiFailure> {
    let pool = state.db.clone();
    let now = now_unix();
    crate::artifacts::refuse_expired(artifact.expires_at)?;

    let platform = install_platform(&artifact.artifact_type, &artifact.metadata)?;

    let base =
        artifact_delivery_base_url(&pool, matches!(platform, ArtifactInstallPlatform::Ios)).await?;
    let warpgate_ticket = if matches!(platform, ArtifactInstallPlatform::Ios) {
        load_warpgate_install_ticket(&pool, &state.encryption_key)
            .await
            .map_err(log_internal_err(
                "warpgate_ticket_error",
                "Failed to load Warpgate install configuration",
            ))?
    } else {
        None
    };
    // An install fetches the manifest and then the file, so its link cannot
    // work once only. Behind a one-time share link it is short instead.
    let longest = if share.is_some_and(|share| share.single_use) {
        ONE_TIME_INSTALL_TTL_SECS
    } else {
        INSTALL_TOKEN_TTL_SECS
    };
    let ttl_secs = artifact
        .expires_at
        .map(|expires_at| (expires_at - now).min(longest))
        .unwrap_or(longest);
    let (token_id, token, prefix, expires_at) =
        create_download_token(&pool, &artifact.id, user_id, ttl_secs, false, purpose)
            .await
            .map_err(log_internal_err(
                "db_error",
                "Failed to create install link",
            ))?;
    if let Some(share) = share {
        // Revoking the share link then ends this one too.
        // Every install link names the share link it goes back to, and is
        // revoked if that one already is.
        let live: Result<Option<i64>, sqlx::Error> = sqlx::query_scalar(
            "UPDATE artifact_download_tokens SET \
               made_from = COALESCE( \
                 (SELECT made_from FROM artifact_download_tokens WHERE token_hash = ?1), ?1), \
               revoked_at = CASE WHEN EXISTS ( \
                 SELECT 1 FROM artifact_download_tokens root \
                 WHERE root.revoked_at IS NULL AND root.token_hash = COALESCE( \
                   (SELECT made_from FROM artifact_download_tokens WHERE token_hash = ?1), ?1)) \
                 THEN NULL ELSE ?3 END \
             WHERE id = ?2 \
             RETURNING revoked_at IS NULL",
        )
        .bind(&share.token_hash)
        .bind(&token_id)
        .bind(now)
        .fetch_optional(&pool)
        .await;
        if live.is_err() {
            let _ = sqlx::query("DELETE FROM artifact_download_tokens WHERE id = ?1")
                .bind(&token_id)
                .execute(&pool)
                .await;
        }
        let live = live.map_err(log_internal_err(
            "db_error",
            "Failed to create install link",
        ))?;
        if live != Some(1) {
            return Err(unauthorized("invalid_token", "This link was revoked"));
        }
    }

    let download_url = public_endpoint(
        &base,
        &format!("install/artifact/{token}"),
        warpgate_ticket.as_deref(),
    );
    let (install_url, manifest_url) = match platform {
        ArtifactInstallPlatform::Android => (download_url.clone(), None),
        ArtifactInstallPlatform::Ios => {
            let manifest_url = public_endpoint(
                &base,
                &format!("install/ios/{token}/manifest.plist"),
                warpgate_ticket.as_deref(),
            );
            (
                format!(
                    "itms-services://?action=download-manifest&url={}",
                    urlencoding::encode(&manifest_url)
                ),
                Some(manifest_url),
            )
        }
    };

    Ok((
        ArtifactInstallLinkResponse {
            platform,
            install_url,
            download_url,
            manifest_url,
            expires_at,
        },
        token_id,
        prefix,
    ))
}

/// A device install link for an artifact, without a signed-in caller: for a
/// latest link. Checks the artifact is still installable.
pub(crate) async fn install_link_for_artifact(
    state: &AppState,
    artifact_id: &str,
    created_by: &str,
    purpose: &str,
) -> Result<ArtifactInstallLinkResponse, ApiFailure> {
    let artifact = load_install_artifact(&state.db, artifact_id).await?;
    mint_install_link(state, &artifact, created_by, purpose, None)
        .await
        .map(|(link, _, _)| link)
}

/// The device install link behind a share link. It is valid no longer than the
/// share link itself.
pub(crate) async fn install_link_for_share(
    state: &AppState,
    share: &ValidatedDownloadToken,
) -> Result<ArtifactInstallLinkResponse, ApiFailure> {
    let mut artifact = load_install_artifact(&state.db, &share.artifact_id).await?;
    artifact.expires_at = Some(
        artifact
            .expires_at
            .map_or(share.expires_at, |at| at.min(share.expires_at)),
    );
    mint_install_link(
        state,
        &artifact,
        &share.created_by,
        &share.purpose,
        Some(share),
    )
    .await
    .map(|(link, _, _)| link)
}

pub async fn create_install_link(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(artifact_id): Path<String>,
) -> ApiResult<ArtifactInstallLinkResponse> {
    let pool = state.db.clone();
    let artifact = load_install_artifact(&pool, &artifact_id).await?;
    crate::artifacts::require_project_artifact_read(&pool, &auth, &artifact.project_id).await?;

    let (link, token_id, prefix) =
        mint_install_link(&state, &artifact, &auth.0.user_id, "install_page", None).await?;
    let platform = link.platform.clone();
    let expires_at = link.expires_at;
    let details = serde_json::json!({
        "artifact_id": artifact.id,
        "platform": match platform {
            ArtifactInstallPlatform::Android => "android",
            ArtifactInstallPlatform::Ios => "ios",
        },
        "token_prefix": prefix,
        "expires_at": expires_at,
    })
    .to_string();
    crate::store::audit_event(
        &pool,
        Some(&auth.0.user_id),
        "artifact_install_link_generated",
        "artifact_download_token",
        Some(&token_id),
        Some(&details),
    )
    .await;

    info!(
        artifact_id = %artifact_id,
        user_id = %auth.0.user_id,
        "artifact install link generated"
    );

    Ok(Json(link))
}

/// `GET /install/ios/{token}/manifest.plist` — serve an Apple OTA manifest.
pub async fn ios_install_manifest(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
) -> Result<Response, ApiFailure> {
    let pool = state.db.clone();
    let validated = validate_download_token(&pool, &token)
        .await
        .map_err(log_internal_err(
            "db_error",
            "Failed to validate install token",
        ))?
        .ok_or_else(|| {
            unauthorized(
                "invalid_token",
                "Install token is invalid, expired, or already used",
            )
        })?;

    let artifact = load_install_artifact(&pool, &validated.artifact_id).await?;
    crate::artifacts::refuse_expired(artifact.expires_at)?;
    if artifact.artifact_type != "ipa" {
        return Err(api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "artifact_not_installable",
            "This install token does not reference an IPA artifact",
        ));
    }
    let metadata = parse_ios_manifest_metadata(&artifact.metadata).map_err(|message| {
        api_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "ios_artifact_not_installable",
            message,
        )
    })?;
    let base = artifact_delivery_base_url(&pool, true).await?;
    let warpgate_ticket = load_warpgate_install_ticket(&pool, &state.encryption_key)
        .await
        .map_err(log_internal_err(
            "warpgate_ticket_error",
            "Failed to load Warpgate install configuration",
        ))?;
    let download_url = public_endpoint(
        &base,
        &format!("install/artifact/{token}"),
        warpgate_ticket.as_deref(),
    );
    let manifest = ios_manifest(&metadata, &download_url);

    let mut response = (StatusCode::OK, manifest).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}
