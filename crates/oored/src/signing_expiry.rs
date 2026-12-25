//! Certificates and provisioning profiles close to expiring, from both the
//! pipeline signing settings and the app's signing library, and the
//! reminders they are owed.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use oore_contract::{ExpiringSigning, ExpiringSigningKind, ListExpiringSigningResponse};
use serde::Deserialize;
use sqlx::{Row, SqlitePool};

use crate::AppState;
use crate::extractors::AuthUser;
use crate::project_rbac::{ProjectPermission, resolve_effective_project_role, role_allows};
use crate::session::current_has_ability;
use crate::util::{ApiFailure, ApiResult, bad_request, map_store_error, now_unix};

const DAY: i64 = 86_400;
/// Reminders start this far ahead.
pub(crate) const REMINDER_WINDOW: i64 = 30 * DAY;
/// An expiry older than this sends no reminder: it was dealt with or is
/// unused, and a first scan after an upgrade should not report old files.
const EXPIRED_GRACE: i64 = 7 * DAY;

/// How close a file is to expiring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Band {
    Month,
    Week,
    Expired,
}

impl Band {
    pub(crate) fn of(expires_at: i64, now: i64) -> Option<Self> {
        let left = expires_at - now;
        if left <= 0 {
            Some(Self::Expired)
        } else if left <= 7 * DAY {
            Some(Self::Week)
        } else if left <= REMINDER_WINDOW {
            Some(Self::Month)
        } else {
            None
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Month => "month",
            Self::Week => "week",
            Self::Expired => "expired",
        }
    }
}

/// One certificate or profile with an expiry date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Expiry {
    /// Stable across scans, e.g. `pipeline-profile:<id>`.
    pub key: String,
    pub project_id: String,
    pub project_name: String,
    /// "Distribution certificate" or "Profile for com.example.app".
    pub what: String,
    /// The pipeline or signing identity that holds it.
    pub holder: String,
    pub expires_at: i64,
    /// Where to replace it in the web app.
    pub path: String,
    /// The app a provisioning profile is for; None for a certificate.
    pub bundle_id: Option<String>,
    pub source: Source,
    /// False while iOS signing is off in the pipeline that holds it. Every
    /// signing mode hands builds the stored files, also the ones Oore got from
    /// App Store Connect, and nothing renews those by itself.
    pub in_use: bool,
}

/// What holds a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Source {
    Pipeline(String),
    /// A signing identity in the app's library.
    Library(String),
}

/// Every certificate and profile that expires between `from` and `until`,
/// soonest first.
pub(crate) async fn expiring(
    pool: &SqlitePool,
    from: i64,
    until: i64,
) -> sqlx::Result<Vec<Expiry>> {
    let mut found = Vec::new();
    let rows = sqlx::query(
        "SELECT 'pipeline-certificate:' || pl.id AS key, pl.id AS pipeline_id, pl.name AS holder, \
                p.id AS project_id, p.name AS project_name, \
                'Distribution certificate' AS what, NULL AS bundle_id, s.p12_expires_at AS expires_at, \
                s.enabled = 1 AS in_use \
         FROM pipeline_ios_signing_settings s \
         JOIN pipelines pl ON pl.id = s.pipeline_id JOIN projects p ON p.id = pl.project_id \
         WHERE s.p12_expires_at BETWEEN ?1 AND ?2 AND s.identity_id IS NULL \
         UNION ALL \
         SELECT 'pipeline-profile:' || pp.id, pl.id, pl.name, p.id, p.name, \
                'Profile for ' || pp.bundle_id, pp.bundle_id, pp.expires_at, \
                EXISTS (SELECT 1 FROM pipeline_ios_signing_settings s \
                        WHERE s.pipeline_id = pp.pipeline_id AND s.enabled = 1) \
         FROM pipeline_ios_provisioning_profiles pp \
         JOIN pipelines pl ON pl.id = pp.pipeline_id JOIN projects p ON p.id = pl.project_id \
         WHERE pp.expires_at BETWEEN ?1 AND ?2 \
           AND NOT EXISTS (SELECT 1 FROM pipeline_ios_signing_settings s \
                           WHERE s.pipeline_id = pp.pipeline_id AND s.identity_id IS NOT NULL)",
    )
    .bind(from)
    .bind(until)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let project_id: String = row.get("project_id");
        let pipeline_id: String = row.get("pipeline_id");
        found.push(Expiry {
            key: row.get("key"),
            path: format!("/apps/{project_id}/pipelines/{pipeline_id}"),
            project_id,
            project_name: row.get("project_name"),
            what: row.get("what"),
            holder: row.get("holder"),
            expires_at: row.get("expires_at"),
            bundle_id: row.get("bundle_id"),
            in_use: row.get("in_use"),
            source: Source::Pipeline(pipeline_id),
        });
    }

    let identities = sqlx::query(
        "SELECT i.id, i.name, i.summary, p.id AS project_id, p.name AS project_name \
         FROM project_signing_identities i JOIN projects p ON p.id = i.project_id \
         WHERE i.kind = 'ios_distribution'",
    )
    .fetch_all(pool)
    .await?;
    for row in identities {
        let id: String = row.get("id");
        let project_id: String = row.get("project_id");
        let project_name: String = row.get("project_name");
        let holder: String = row.get("name");
        let summary = crate::signing_identities::parse_summary(&row.get::<String, _>("summary"));
        let dates = summary
            .expires_at
            .map(|at| {
                (
                    format!("library-certificate:{id}"),
                    "Distribution certificate".to_string(),
                    at,
                    None,
                )
            })
            .into_iter()
            .chain(summary.profiles.into_iter().filter_map(|profile| {
                profile.expires_at.map(|at| {
                    (
                        format!("library-profile:{id}:{}", profile.bundle_id),
                        format!("Profile for {}", profile.bundle_id),
                        at,
                        Some(profile.bundle_id),
                    )
                })
            }));
        for (key, what, expires_at, bundle_id) in dates {
            if (from..=until).contains(&expires_at) {
                found.push(Expiry {
                    key,
                    project_id: project_id.clone(),
                    project_name: project_name.clone(),
                    what,
                    holder: holder.clone(),
                    expires_at,
                    path: format!("/projects/{project_id}?tab=settings"),
                    bundle_id,
                    source: Source::Library(id.clone()),
                    in_use: true,
                });
            }
        }
    }
    found.sort_by(|a, b| {
        a.expires_at
            .cmp(&b.expires_at)
            .then_with(|| a.key.cmp(&b.key))
    });
    Ok(found)
}

#[derive(Debug, Deserialize)]
pub struct ExpiringSigningQuery {
    pub days: Option<i64>,
}

/// `GET /v1/signing/expiring` — signing files that expire soon or already
/// have, in every app the caller may see.
pub async fn list_expiring_signing(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<ExpiringSigningQuery>,
) -> ApiResult<ListExpiringSigningResponse> {
    let days = params.days.unwrap_or(REMINDER_WINDOW / DAY);
    if !(1..=365).contains(&days) {
        return Err(bad_request(
            "invalid_input",
            "days must be between 1 and 365",
        ));
    }
    let signing = expiring_for(&state.db, &auth, now_unix() + days * DAY).await?;
    Ok(Json(ListExpiringSigningResponse { signing }))
}

async fn expiring_for(
    pool: &SqlitePool,
    auth: &AuthUser,
    until: i64,
) -> Result<Vec<ExpiringSigning>, ApiFailure> {
    let found = expiring(pool, 0, until)
        .await
        .map_err(map_store_error("Failed to list expiring signing files"))?;
    let mut roles = HashMap::new();
    let mut signing = Vec::new();
    for expiry in found.into_iter().filter(|expiry| expiry.in_use) {
        if !roles.contains_key(&expiry.project_id) {
            let role = resolve_effective_project_role(
                pool,
                &auth.0.user_id,
                &auth.0.role,
                &expiry.project_id,
                &auth.0.auth_source,
            )
            .await?;
            roles.insert(expiry.project_id.clone(), role);
        }
        // As the library's and the pipeline's own signing routes ask.
        let (permission, identity_id, pipeline_id) = match expiry.source {
            Source::Library(id) => (ProjectPermission::Read, Some(id), None),
            Source::Pipeline(id) => (ProjectPermission::ManagePipelines, None, Some(id)),
        };
        if !role_allows(&roles[&expiry.project_id], permission)
            || !current_has_ability(permission.ability())
        {
            continue;
        }
        signing.push(ExpiringSigning {
            key: expiry.key,
            project_id: expiry.project_id,
            project_name: expiry.project_name,
            kind: if expiry.bundle_id.is_some() {
                ExpiringSigningKind::Profile
            } else {
                ExpiringSigningKind::Certificate
            },
            bundle_id: expiry.bundle_id,
            name: expiry.holder,
            identity_id,
            pipeline_id,
            expires_at: expiry.expires_at,
        });
    }
    Ok(signing)
}

/// The certificate and profiles a pipeline signs its iOS builds with, from
/// its own signing settings or the library identity it uses, as what each
/// file is and when it expires, soonest first. None when its iOS signing is
/// off, so files no build uses are not reported.
pub(crate) async fn pipeline_files(
    pool: &SqlitePool,
    pipeline_id: &str,
) -> sqlx::Result<Vec<(String, i64)>> {
    let settings: Option<(Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT identity_id, p12_expires_at FROM pipeline_ios_signing_settings \
         WHERE pipeline_id = ?1 AND enabled = 1",
    )
    .bind(pipeline_id)
    .fetch_optional(pool)
    .await?;
    let Some((identity_id, certificate)) = settings else {
        return Ok(Vec::new());
    };
    let mut files = Vec::new();
    match identity_id {
        Some(identity_id) => {
            let summary: Option<String> =
                sqlx::query_scalar("SELECT summary FROM project_signing_identities WHERE id = ?1")
                    .bind(&identity_id)
                    .fetch_optional(pool)
                    .await?;
            let summary = summary
                .map(|raw| crate::signing_identities::parse_summary(&raw))
                .unwrap_or_default();
            if let Some(at) = summary.expires_at {
                files.push(("Distribution certificate".to_string(), at));
            }
            for profile in summary.profiles {
                if let Some(at) = profile.expires_at {
                    files.push((format!("Profile for {}", profile.bundle_id), at));
                }
            }
        }
        None => {
            if let Some(at) = certificate {
                files.push(("Distribution certificate".to_string(), at));
            }
            let profiles: Vec<(String, Option<i64>)> = sqlx::query_as(
                "SELECT bundle_id, expires_at FROM pipeline_ios_provisioning_profiles \
                 WHERE pipeline_id = ?1",
            )
            .bind(pipeline_id)
            .fetch_all(pool)
            .await?;
            for (bundle_id, expires_at) in profiles {
                if let Some(at) = expires_at {
                    files.push((format!("Profile for {bundle_id}"), at));
                }
            }
        }
    }
    files.sort_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    Ok(files)
}

/// Reminders due now: each file a build uses whose band may have no reminder
/// yet, which [`mark_reminded`] settles. A file already in the 7 day band gets
/// that reminder only, not the 30 day one too.
pub(crate) async fn due_reminders(
    pool: &SqlitePool,
    now: i64,
) -> sqlx::Result<Vec<(Expiry, Band)>> {
    let expiring = expiring(pool, now - EXPIRED_GRACE, now + REMINDER_WINDOW).await?;
    Ok(expiring
        .into_iter()
        .filter(|expiry| expiry.in_use)
        .filter_map(|expiry| Some((Band::of(expiry.expires_at, now)?, expiry)))
        .map(|(band, expiry)| (expiry, band))
        .collect())
}

/// Records a reminder as sent. False when it was before, so that none is
/// repeated. Queue the reminder in the same transaction.
pub(crate) async fn mark_reminded(
    conn: &mut sqlx::SqliteConnection,
    expiry: &Expiry,
    band: Band,
    now: i64,
) -> sqlx::Result<bool> {
    let inserted = sqlx::query(
        "INSERT OR IGNORE INTO signing_expiry_notices \
         (credential_key, expires_at, band, project_id, notified_at) VALUES (?1, ?2, ?3, ?4, ?5)",
    )
    .bind(&expiry.key)
    .bind(expiry.expires_at)
    .bind(band.as_str())
    .bind(&expiry.project_id)
    .bind(now)
    .execute(conn)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// "expires in 6 days", "expires tomorrow", "expired".
pub(crate) fn when(expires_at: i64, now: i64) -> String {
    let left = expires_at - now;
    if left <= 0 {
        return "has expired".to_string();
    }
    let days = ((left + DAY / 2) / DAY).max(1);
    if days == 1 {
        "expires tomorrow".to_string()
    } else {
        format!("expires in {days} days")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    async fn pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, created_at, updated_at) \
             VALUES ('u1', 'dev@example.com', 'sub', 0, 0)",
            "INSERT INTO projects (id, name, default_branch, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'main', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'Release', 0, 0)",
        ])
        .await
    }

    async fn sign_builds(pool: &SqlitePool) {
        sqlx::query("UPDATE pipeline_ios_signing_settings SET enabled = 1, mode = 'manual'")
            .execute(pool)
            .await
            .unwrap();
    }

    /// The reminders one scan sends.
    async fn remind(pool: &SqlitePool, now: i64) -> Vec<(Expiry, Band)> {
        let due = due_reminders(pool, now).await.unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let mut sent = Vec::new();
        for (expiry, band) in due {
            if mark_reminded(&mut conn, &expiry, band, now).await.unwrap() {
                sent.push((expiry, band));
            }
        }
        sent
    }

    async fn set_certificate(pool: &SqlitePool, expires_at: i64) {
        sqlx::query(
            "INSERT INTO pipeline_ios_signing_settings (id, pipeline_id, p12_expires_at, created_at, updated_at) \
             VALUES ('s1', 'pl1', ?1, 0, 0) \
             ON CONFLICT(pipeline_id) DO UPDATE SET p12_expires_at = excluded.p12_expires_at",
        )
        .bind(expires_at)
        .execute(pool)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_pipeline_lists_its_own_files_or_its_identity_files() {
        let pool = pool().await;
        assert!(pipeline_files(&pool, "pl1").await.unwrap().is_empty());
        set_certificate(&pool, NOW + 40 * DAY).await;
        assert!(
            pipeline_files(&pool, "pl1").await.unwrap().is_empty(),
            "signing is off"
        );
        sqlx::query("UPDATE pipeline_ios_signing_settings SET enabled = 1")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO pipeline_ios_provisioning_profiles (id, pipeline_id, bundle_id, expires_at, created_at, updated_at) \
             VALUES ('pp1', 'pl1', 'com.shop', ?1, 0, 0)",
        )
        .bind(NOW + 10 * DAY)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(
            pipeline_files(&pool, "pl1").await.unwrap(),
            [
                ("Profile for com.shop".to_string(), NOW + 10 * DAY),
                ("Distribution certificate".to_string(), NOW + 40 * DAY),
            ]
        );

        sqlx::query(
            "INSERT INTO project_signing_identities (id, project_id, name, kind, summary, material_encrypted, created_at, updated_at) \
             VALUES ('i1', 'p1', 'App Store', 'ios_distribution', ?1, 'x', 0, 0)",
        )
        .bind(serde_json::json!({ "expires_at": NOW + 5 * DAY, "profiles": [] }).to_string())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("UPDATE pipeline_ios_signing_settings SET identity_id = 'i1'")
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            pipeline_files(&pool, "pl1").await.unwrap(),
            [("Distribution certificate".to_string(), NOW + 5 * DAY)]
        );
    }

    #[test]
    fn bands_and_wording() {
        assert_eq!(Band::of(NOW + 31 * DAY, NOW), None);
        assert_eq!(Band::of(NOW + 30 * DAY, NOW), Some(Band::Month));
        assert_eq!(Band::of(NOW + 7 * DAY, NOW), Some(Band::Week));
        assert_eq!(Band::of(NOW, NOW), Some(Band::Expired));
        assert_eq!(when(NOW + 6 * DAY, NOW), "expires in 6 days");
        assert_eq!(when(NOW + DAY, NOW), "expires tomorrow");
        assert_eq!(when(NOW + 60, NOW), "expires tomorrow");
        assert_eq!(when(NOW - 1, NOW), "has expired");
    }

    #[tokio::test]
    async fn each_band_reminds_once_and_a_replaced_file_starts_again() {
        let pool = pool().await;
        let expires = NOW + 20 * DAY;
        set_certificate(&pool, expires).await;
        sign_builds(&pool).await;
        sqlx::query(
            "INSERT INTO project_signing_identities (id, project_id, name, kind, summary, material_encrypted, created_at, updated_at) \
             VALUES ('i1', 'p1', 'App Store', 'ios_distribution', ?1, 'x', 0, 0)",
        )
        .bind(
            serde_json::json!({
                "expires_at": NOW + 400 * DAY,
                "profiles": [{ "bundle_id": "com.shop", "expires_at": NOW + 3 * DAY }],
            })
            .to_string(),
        )
        .execute(&pool)
        .await
        .unwrap();

        let due = remind(&pool, NOW).await;
        let found: Vec<(&str, Band)> = due.iter().map(|(e, b)| (e.key.as_str(), *b)).collect();
        assert_eq!(
            found,
            [
                ("library-profile:i1:com.shop", Band::Week),
                ("pipeline-certificate:pl1", Band::Month),
            ]
        );
        assert_eq!(due[1].0.path, "/apps/p1/pipelines/pl1");
        assert_eq!(due[0].0.what, "Profile for com.shop");

        // Nothing new an hour later.
        assert!(remind(&pool, NOW + 3600).await.is_empty());

        // The certificate reaches 7 days, then expires.
        let at_week = expires - 6 * DAY;
        let due = remind(&pool, at_week).await;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].1, Band::Week);
        let due = remind(&pool, expires + 60).await;
        assert!(
            due.iter()
                .any(|(e, b)| e.key == "pipeline-certificate:pl1" && *b == Band::Expired)
        );

        // A new certificate is a new expiry date: reminders start again.
        set_certificate(&pool, NOW + 25 * DAY).await;
        let due = remind(&pool, NOW).await;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].1, Band::Month);
    }

    #[tokio::test]
    async fn files_no_build_uses_send_nothing() {
        let pool = pool().await;
        set_certificate(&pool, NOW + 5 * DAY).await;
        sqlx::query("UPDATE pipeline_ios_signing_settings SET enabled = 0")
            .execute(&pool)
            .await
            .unwrap();
        assert!(remind(&pool, NOW).await.is_empty());
    }

    #[tokio::test]
    async fn files_from_app_store_connect_send_reminders_too() {
        let pool = pool().await;
        set_certificate(&pool, NOW + 5 * DAY).await;
        sqlx::query("UPDATE pipeline_ios_signing_settings SET enabled = 1, mode = 'api'")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO pipeline_ios_provisioning_profiles (id, pipeline_id, bundle_id, expires_at, created_at, updated_at) \
             VALUES ('pp1', 'pl1', 'com.shop', ?1, 0, 0)",
        )
        .bind(NOW + 6 * DAY)
        .execute(&pool)
        .await
        .unwrap();
        let sent = remind(&pool, NOW).await;
        let keys: Vec<&str> = sent.iter().map(|(expiry, _)| expiry.key.as_str()).collect();
        assert_eq!(keys, ["pipeline-certificate:pl1", "pipeline-profile:pp1"]);
        assert_eq!(pipeline_files(&pool, "pl1").await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn long_expired_files_send_nothing() {
        let pool = pool().await;
        set_certificate(&pool, NOW - 30 * DAY).await;
        sign_builds(&pool).await;
        assert!(remind(&pool, NOW).await.is_empty());
    }
}
