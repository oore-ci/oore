//! The logo an app wears in the web UI.
//!
//! A person can upload one. Without it Oore shows the app's own icon, read
//! from the default branch through the source provider, and without that the
//! picture of the repository or its owner. Every picture is decoded and kept
//! as a small PNG, so what is served never is a file somebody sent.
//!
//! Oore looks when a project gets its source, when a push touches an icon,
//! and once a week for what no push tells it.

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use image::codecs::png::PngEncoder;
use image::imageops::{self, FilterType};
use image::{DynamicImage, GenericImageView, ImageDecoder, ImageEncoder, ImageReader, RgbaImage};
use oore_contract::{
    ListProjectLogosResponse, PROJECT_LOGO_MAX_BYTES, ProjectLogo, ProjectLogoSource,
    UpdateProjectLogoRequest,
};
use sqlx::{QueryBuilder, Row, Sqlite, SqlitePool};
use tracing::{info, warn};
use uuid::Uuid;

use crate::AppState;
use crate::app_icon::{IconCandidate, candidates, image_in_set, is_icon_path};
use crate::extractors::AuthUser;
use crate::project_rbac::{ProjectPermission, require_project_access};
use crate::repository_config_files::{default_branch, projects_of_repository};
use crate::repository_workflows::{
    ProjectSource, list_repository_files, load_project_source, read_repository_bytes,
    read_repository_picture, resolve_source_branch,
};
use crate::util::{
    ApiFailure, ApiResult, api_err, bad_request, conflict, decode_b64, log_internal_err,
    map_store_error, not_found, now_unix,
};

/// Body limit of the upload route: a base64 image and its JSON around it.
pub const MAX_LOGO_REQUEST_BYTES: usize = PROJECT_LOGO_MAX_BYTES.div_ceil(3) * 4 + 1024;
/// The side of the kept image: sharp at the largest place that shows it.
const SIDE: u32 = 192;
/// Larger pictures are refused before they are decoded.
const MAX_SOURCE_SIDE: u32 = 4096;
const MAX_DECODED_BYTES: u64 = 128 * 1024 * 1024;
/// Icons tried before the repository's picture is taken instead.
const MAX_TRIES: usize = 4;

const WEEK: i64 = 7 * 24 * 60 * 60;
const DAY: i64 = 24 * 60 * 60;
const MONITOR_EVERY: Duration = Duration::from_secs(5 * 60);

/// One look at a time: the pictures are large and nobody waits for them.
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ── Pictures ────────────────────────────────────────────────────

/// Decodes a PNG, JPEG or WebP image and gives it back as a square PNG of at
/// most [`SIDE`] pixels. A picture that is not square is centred on nothing.
fn small_png(bytes: &[u8]) -> Result<Vec<u8>, image::ImageError> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let colours = decoder.icc_profile()?;
    let turned = decoder.orientation()?;
    let mut picture = DynamicImage::from_decoder(decoder)?;
    picture.apply_orientation(turned);
    // The kept image is RGB, which a grey or CMYK profile does not describe.
    let colours = colours
        .filter(|profile| picture.color().has_color() && profile.get(16..20) == Some(b"RGB "));
    let picture = without_margin(&picture)
        .ok_or_else(|| image::ImageError::IoError(std::io::Error::other("the picture is empty")))?;
    let picture = if picture.width().max(picture.height()) > SIDE {
        picture.resize(SIDE, SIDE, FilterType::Lanczos3)
    } else {
        picture
    }
    .to_rgba8();
    let side = picture.width().max(picture.height());
    let mut square = RgbaImage::new(side, side);
    imageops::replace(
        &mut square,
        &picture,
        i64::from((side - picture.width()) / 2),
        i64::from((side - picture.height()) / 2),
    );
    let mut png = Vec::new();
    let mut encoder = PngEncoder::new(&mut png);
    if let Some(colours) = colours {
        // An encoder that cannot keep the profile still writes the picture.
        let _ = encoder.set_icc_profile(colours);
    }
    encoder.write_image(&square, side, side, image::ExtendedColorType::Rgba8)?;
    Ok(png)
}

/// The picture without the see-through margin around it, which macOS and
/// Android icons have and which makes a small logo smaller. `None` when all of
/// it is see-through.
fn without_margin(picture: &DynamicImage) -> Option<DynamicImage> {
    const SEEN: u8 = 8;
    if !picture.color().has_alpha() {
        return Some(picture.clone());
    }
    let (mut left, mut top) = picture.dimensions();
    let (mut right, mut bottom) = (0, 0);
    for (x, y, pixel) in picture.pixels() {
        if pixel.0[3] >= SEEN {
            (left, top) = (left.min(x), top.min(y));
            (right, bottom) = (right.max(x), bottom.max(y));
        }
    }
    (left <= right && top <= bottom)
        .then(|| picture.crop_imm(left, top, right - left + 1, bottom - top + 1))
}

async fn shrink(bytes: Vec<u8>) -> Option<Vec<u8>> {
    tokio::task::spawn_blocking(move || small_png(&bytes).ok())
        .await
        .ok()
        .flatten()
}

// ── Store ───────────────────────────────────────────────────────

fn source_name(source: ProjectLogoSource) -> &'static str {
    match source {
        ProjectLogoSource::Custom => "custom",
        ProjectLogoSource::App => "app",
        ProjectLogoSource::Repository => "repository",
    }
}

/// Keeps a picture. The same picture again keeps its address, so nobody
/// downloads it twice.
async fn save<'e, E>(
    executor: E,
    project_id: &str,
    source: ProjectLogoSource,
    image: &[u8],
) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    sqlx::query(
        "INSERT INTO project_logos (project_id, source, image_key, image, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (project_id, source) DO UPDATE SET image_key = excluded.image_key, \
             image = excluded.image, updated_at = excluded.updated_at \
         WHERE project_logos.image <> excluded.image",
    )
    .bind(project_id)
    .bind(source_name(source))
    .bind(Uuid::new_v4().simple().to_string())
    .bind(image)
    .bind(now_unix())
    .execute(executor)
    .await?;
    Ok(())
}

fn row_to_logo(row: &sqlx::sqlite::SqliteRow) -> ProjectLogo {
    ProjectLogo {
        project_id: row.get("project_id"),
        source: match row.get::<String, _>("source").as_str() {
            "custom" => ProjectLogoSource::Custom,
            "app" => ProjectLogoSource::App,
            _ => ProjectLogoSource::Repository,
        },
        url: format!(
            "/v1/public/project-logos/{}",
            row.get::<String, _>("image_key")
        ),
    }
}

// ── Looking in the source ───────────────────────────────────────

/// The app's own icon at `sha`, made small. `Ok(None)` when the repository
/// has none that can be read.
async fn find_app_icon(
    pool: &SqlitePool,
    encryption_key: &[u8],
    source: &ProjectSource,
    sha: &str,
    app_name: &str,
) -> Result<Option<Vec<u8>>, ApiFailure> {
    let read = |path: String| async move {
        match read_repository_bytes(
            pool,
            encryption_key,
            source,
            &path,
            sha,
            PROJECT_LOGO_MAX_BYTES,
        )
        .await
        {
            // Too large to be an icon: the next one may do.
            Err((StatusCode::PAYLOAD_TOO_LARGE, _)) => Ok(None),
            Err((_, body)) if body.0.code == "source_response_too_large" => Ok(None),
            other => other,
        }
    };
    let files = list_repository_files(pool, encryption_key, source, sha).await?;
    for candidate in candidates(&files, app_name).into_iter().take(MAX_TRIES) {
        let path = match candidate {
            IconCandidate::File(path) => Some(path),
            IconCandidate::Set { contents, images } => {
                let contents = match contents {
                    Some(path) => read(path).await?,
                    None => None,
                };
                let contents = contents.and_then(|bytes| String::from_utf8(bytes).ok());
                image_in_set(contents.as_deref(), &images)
            }
        };
        let Some(path) = path else { continue };
        if let Some(bytes) = read(path).await?
            && let Some(image) = shrink(bytes).await
        {
            return Ok(Some(image));
        }
    }
    Ok(None)
}

struct Seen {
    sha: String,
    logo: Option<(ProjectLogoSource, Vec<u8>)>,
}

/// `Ok(None)` when there is nothing new to read.
async fn look(
    pool: &SqlitePool,
    encryption_key: &[u8],
    project_id: &str,
    source: &ProjectSource,
    pushed: Option<(&str, &str)>,
) -> Result<Option<Seen>, ApiFailure> {
    let branch = default_branch(pool, project_id)
        .await
        .map_err(map_store_error("Failed to look for a logo"))?
        .ok_or_else(|| {
            conflict(
                "missing_default_branch",
                "The project has no branch to read",
            )
        })?;
    let sha = match pushed {
        Some((to, _)) if to != branch => return Ok(None),
        Some((_, sha)) => sha.to_string(),
        None => resolve_source_branch(pool, encryption_key, source, &branch).await?,
    };
    let name: String = sqlx::query_scalar("SELECT name FROM projects WHERE id = ?1")
        .bind(project_id)
        .fetch_one(pool)
        .await
        .map_err(map_store_error("Failed to look for a logo"))?;
    if let Some(icon) = find_app_icon(pool, encryption_key, source, &sha, &name).await? {
        return Ok(Some(Seen {
            sha,
            logo: Some((ProjectLogoSource::App, icon)),
        }));
    }
    let picture =
        read_repository_picture(pool, encryption_key, source, PROJECT_LOGO_MAX_BYTES).await?;
    let picture = match picture {
        Some(bytes) => shrink(bytes).await,
        None => None,
    };
    Ok(Some(Seen {
        sha,
        logo: picture.map(|image| (ProjectLogoSource::Repository, image)),
    }))
}

/// Writes down what was found, unless the project got another source since.
async fn keep(
    pool: &SqlitePool,
    project_id: &str,
    repository_id: &str,
    seen: Result<Seen, String>,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let same: bool = sqlx::query_scalar(
        "SELECT COUNT(*) > 0 FROM projects WHERE id = ?1 AND repository_id = ?2",
    )
    .bind(project_id)
    .bind(repository_id)
    .fetch_one(&mut *tx)
    .await?;
    if !same {
        return Ok(());
    }
    let (sha, error) = match seen {
        Ok(Seen { sha, logo }) => {
            let found = logo.as_ref().map(|(source, _)| source_name(*source));
            sqlx::query(
                "DELETE FROM project_logos \
                 WHERE project_id = ?1 AND source <> 'custom' AND source IS NOT ?2",
            )
            .bind(project_id)
            .bind(found)
            .execute(&mut *tx)
            .await?;
            if let Some((source, image)) = &logo {
                save(&mut *tx, project_id, *source, image).await?;
            }
            (Some(sha), None)
        }
        // What was found before a failed look still holds.
        Err(error) => (None, Some(error)),
    };
    sqlx::query(
        "INSERT INTO project_logo_scans (project_id, sha, error, scanned_at) \
         VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (project_id) DO UPDATE SET sha = COALESCE(excluded.sha, sha), \
             error = excluded.error, scanned_at = excluded.scanned_at",
    )
    .bind(project_id)
    .bind(sha)
    .bind(error)
    .bind(now_unix())
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// Looks for a project's logo in its source. `pushed` is the `(branch,
/// commit)` a webhook reported; a push to another branch changes nothing.
pub(crate) async fn refresh(
    pool: &SqlitePool,
    encryption_key: &[u8],
    project_id: &str,
    pushed: Option<(&str, &str)>,
) {
    let _guard = REFRESH_LOCK.lock().await;
    let repository_id: Option<String> =
        sqlx::query_scalar("SELECT repository_id FROM projects WHERE id = ?1")
            .bind(project_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .flatten();
    let Some(repository_id) = repository_id else {
        return;
    };
    let seen = match load_project_source(pool, project_id).await {
        Ok(source) => look(pool, encryption_key, project_id, &source, pushed).await,
        Err(failure) => Err(failure),
    };
    let seen = match seen {
        Ok(Some(seen)) => Ok(seen),
        Ok(None) => return,
        Err((status, body)) => {
            warn!(project_id, %status, error = %body.0.error, "could not look for a project's logo");
            Err(body.0.error)
        }
    };
    if let Ok(Seen { sha, logo }) = &seen {
        let found = logo.as_ref().map(|(source, _)| source_name(*source));
        info!(project_id, commit = %sha, found, "looked for a project's logo");
    }
    if let Err(e) = keep(pool, project_id, &repository_id, seen).await {
        warn!(error = %e, project_id, "failed to keep a project's logo");
    }
}

pub(crate) fn spawn_refresh(pool: SqlitePool, encryption_key: Vec<u8>, project_id: String) {
    tokio::spawn(async move { refresh(&pool, &encryption_key, &project_id, None).await });
}

/// Whether a push may have changed an app's icon: it touches one, or the
/// provider did not list its files.
pub(crate) fn push_touches_icons(changed_files: Option<&[String]>) -> bool {
    changed_files.is_none_or(|files| files.iter().any(|path| is_icon_path(path)))
}

pub(crate) fn spawn_push_refresh(
    pool: SqlitePool,
    encryption_key: Vec<u8>,
    integration_id: String,
    repo_full_name: String,
    branch: String,
    commit_sha: String,
) {
    tokio::spawn(async move {
        for project_id in projects_of_repository(&pool, &integration_id, &repo_full_name).await {
            let pushed = Some((branch.as_str(), commit_sha.as_str()));
            refresh(&pool, &encryption_key, &project_id, pushed).await;
        }
    });
}

/// Projects never looked at, then those whose last look failed a day ago or
/// is a week old.
async fn due(pool: &SqlitePool, now: i64) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT p.id FROM projects p LEFT JOIN project_logo_scans s ON s.project_id = p.id \
         WHERE p.repository_id IS NOT NULL \
           AND (s.scanned_at IS NULL OR s.scanned_at < ?1 \
                OR (s.error IS NOT NULL AND s.scanned_at < ?2)) \
         ORDER BY s.scanned_at IS NOT NULL, s.scanned_at",
    )
    .bind(now - WEEK)
    .bind(now - DAY)
    .fetch_all(pool)
    .await
}

pub fn start_logo_monitor(state: Arc<AppState>) {
    tokio::spawn(async move {
        loop {
            // Not before the daemon has settled.
            tokio::time::sleep(Duration::from_secs(10)).await;
            match due(&state.db, now_unix()).await {
                Ok(projects) => {
                    for project_id in projects {
                        refresh(&state.db, &state.encryption_key, &project_id, None).await;
                    }
                }
                Err(e) => warn!(error = %e, "failed to list projects without a logo"),
            }
            tokio::time::sleep(MONITOR_EVERY).await;
        }
    });
}

// ── Handlers ────────────────────────────────────────────────────

/// Keeps a query on `projects p` to the apps the caller can see.
fn push_visible(query: &mut QueryBuilder<Sqlite>, auth: &AuthUser) {
    if auth.0.role != "owner" && auth.0.role != "admin" {
        query
            .push(" AND EXISTS (SELECT 1 FROM project_members pm WHERE pm.project_id = p.id AND pm.user_id = ")
            .push_bind(auth.0.user_id.clone())
            .push(")");
    }
    if let Some(limit) = crate::session::current_project_limit_sql("p.id") {
        query.push(" AND ").push(limit);
    }
}

/// `GET /v1/project-logos`
pub async fn list_project_logos(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<ListProjectLogosResponse> {
    let mut logos = QueryBuilder::<Sqlite>::new(
        "SELECT l.project_id, l.source, l.image_key FROM project_logos l \
         JOIN projects p ON p.id = l.project_id \
         WHERE l.source = (SELECT best.source FROM project_logos best \
             WHERE best.project_id = l.project_id \
             ORDER BY CASE best.source WHEN 'custom' THEN 0 WHEN 'app' THEN 1 ELSE 2 END LIMIT 1)",
    );
    push_visible(&mut logos, &auth);
    let rows = logos
        .build()
        .fetch_all(&state.db)
        .await
        .map_err(map_store_error("Failed to list logos"))?;
    let mut pending = QueryBuilder::<Sqlite>::new(
        "SELECT COUNT(*) > 0 FROM projects p WHERE p.repository_id IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM project_logo_scans s WHERE s.project_id = p.id)",
    );
    push_visible(&mut pending, &auth);
    let pending: bool = pending
        .build_query_scalar()
        .fetch_one(&state.db)
        .await
        .map_err(map_store_error("Failed to list logos"))?;
    Ok(Json(ListProjectLogosResponse {
        logos: rows.iter().map(row_to_logo).collect(),
        pending,
    }))
}

async fn require_writable(
    state: &AppState,
    auth: &AuthUser,
    project_id: &str,
) -> Result<(), ApiFailure> {
    require_project_access(&state.db, &auth.0, project_id, ProjectPermission::Write).await?;
    let exists: bool = sqlx::query_scalar("SELECT COUNT(*) > 0 FROM projects WHERE id = ?1")
        .bind(project_id)
        .fetch_one(&state.db)
        .await
        .map_err(map_store_error("Failed to load the project"))?;
    if exists {
        Ok(())
    } else {
        Err(not_found("not_found", "Project not found"))
    }
}

/// `PUT /v1/projects/{project_id}/logo`
pub async fn set_project_logo(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
    Json(request): Json<UpdateProjectLogoRequest>,
) -> ApiResult<ProjectLogo> {
    require_writable(&state, &auth, &project_id).await?;
    let bytes = decode_b64(
        request.image_base64.trim(),
        "invalid_input",
        "image_base64 is not valid base64",
    )?;
    if bytes.len() > PROJECT_LOGO_MAX_BYTES {
        return Err(api_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            "The logo must be 5 MiB or smaller",
        ));
    }
    let image = shrink(bytes).await.ok_or_else(|| {
        bad_request(
            "invalid_input",
            "The logo must be a PNG, JPEG or WebP image of at most 4096 by 4096 pixels",
        )
    })?;
    save(&state.db, &project_id, ProjectLogoSource::Custom, &image)
        .await
        .map_err(map_store_error("Failed to save the logo"))?;
    let row = sqlx::query(
        "SELECT project_id, source, image_key FROM project_logos \
         WHERE project_id = ?1 AND source = 'custom'",
    )
    .bind(&project_id)
    .fetch_one(&state.db)
    .await
    .map_err(map_store_error("Failed to save the logo"))?;
    audit(&state, &auth, "project_logo_updated", &project_id).await;
    Ok(Json(row_to_logo(&row)))
}

/// `DELETE /v1/projects/{project_id}/logo`
pub async fn remove_project_logo(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Path(project_id): Path<String>,
) -> Result<StatusCode, ApiFailure> {
    require_writable(&state, &auth, &project_id).await?;
    let removed =
        sqlx::query("DELETE FROM project_logos WHERE project_id = ?1 AND source = 'custom'")
            .bind(&project_id)
            .execute(&state.db)
            .await
            .map_err(map_store_error("Failed to remove the logo"))?;
    if removed.rows_affected() > 0 {
        audit(&state, &auth, "project_logo_removed", &project_id).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn audit(state: &AppState, auth: &AuthUser, action: &str, project_id: &str) {
    crate::store::audit_event(
        &state.db,
        Some(&auth.0.user_id),
        action,
        "project",
        Some(project_id),
        None,
    )
    .await;
}

/// `GET /v1/public/project-logos/{key}`
pub async fn get_project_logo_image(
    State(state): State<Arc<AppState>>,
    Path(key): Path<String>,
) -> Result<Response, ApiFailure> {
    let image: Vec<u8> = sqlx::query_scalar("SELECT image FROM project_logos WHERE image_key = ?1")
        .bind(&key)
        .fetch_optional(&state.db)
        .await
        .map_err(map_store_error("Failed to load the logo"))?
        .ok_or_else(|| not_found("not_found", "Logo not found"))?;
    Response::builder()
        .header(header::CONTENT_TYPE, "image/png")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        // Another picture has another address.
        .header(
            header::CACHE_CONTROL,
            "private, max-age=31536000, immutable",
        )
        .body(Body::from(image))
        .map_err(log_internal_err(
            "response_error",
            "Failed to return the logo",
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    async fn pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'a@example.com', 'sub', 'owner', 0, 0); \
             INSERT INTO integrations (id, provider, host_url, auth_mode, status, created_by, created_at, updated_at) \
             VALUES ('i1', 'local_git', 'local://filesystem', 'local_path', 'active', 'u1', 0, 0); \
             INSERT INTO integration_installations (id, integration_id, external_id, account_name, account_type, permissions, created_at, updated_at) \
             VALUES ('n1', 'i1', 'x', 'local', 'filesystem', '{}', 0, 0);",
        ])
        .await
    }

    /// A project whose source is the Git repository at `at`.
    async fn add_project(pool: &SqlitePool, id: &str, at: &std::path::Path) {
        sqlx::query(
            "INSERT INTO integration_repositories (id, installation_id, external_id, full_name, default_branch, is_private, html_url, created_at, updated_at) \
             VALUES (?1, 'n1', ?2, ?1, 'main', 1, ?2, 0, 0)",
        )
        .bind(format!("repo-{id}"))
        .bind(at.to_str().unwrap())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO projects (id, name, repository_id, default_branch, created_by, created_at, updated_at) \
             VALUES (?1, 'Shop', ?2, 'main', 'u1', 0, 0)",
        )
        .bind(id)
        .bind(format!("repo-{id}"))
        .execute(pool)
        .await
        .unwrap();
    }

    fn picture(width: u32, height: u32, colour: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        RgbaImage::from_pixel(width, height, image::Rgba(colour))
            .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .unwrap();
        bytes
    }

    fn git(at: &std::path::Path, args: &[&str]) {
        let done = Command::new("git")
            .arg("-C")
            .arg(at)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    fn commit(at: &std::path::Path, path: &str, bytes: &[u8]) {
        let file = at.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, bytes).unwrap();
        git(at, &["add", "."]);
        git(at, &["commit", "-q", "-m", "change"]);
    }

    async fn stored(pool: &SqlitePool, id: &str) -> Vec<(String, String)> {
        sqlx::query_as(
            "SELECT source, image_key FROM project_logos WHERE project_id = ?1 ORDER BY source",
        )
        .bind(id)
        .fetch_all(pool)
        .await
        .unwrap()
    }

    async fn scan_error(pool: &SqlitePool, id: &str) -> Option<String> {
        sqlx::query_scalar("SELECT error FROM project_logo_scans WHERE project_id = ?1")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    const ICON: &str = "ios/Runner/Assets.xcassets/AppIcon.appiconset/Icon-App-1024x1024@1x.png";

    #[tokio::test]
    async fn the_icon_in_the_repository_is_found_and_followed() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        commit(dir.path(), "README.md", b"hello");
        let pool = pool().await;
        add_project(&pool, "p1", dir.path()).await;
        assert_eq!(due(&pool, now_unix()).await.unwrap(), ["p1"]);

        refresh(&pool, &[0; 32], "p1", None).await;
        assert_eq!(scan_error(&pool, "p1").await, None);
        assert!(stored(&pool, "p1").await.is_empty());
        assert!(due(&pool, now_unix()).await.unwrap().is_empty());
        assert_eq!(due(&pool, now_unix() + WEEK + 60).await.unwrap(), ["p1"]);

        commit(dir.path(), ICON, &picture(1024, 1024, [200, 30, 30, 255]));
        refresh(&pool, &[0; 32], "p1", None).await;
        let first = stored(&pool, "p1").await;
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].0, "app");

        // Looking again at the same icon keeps its address.
        commit(dir.path(), "README.md", b"hello again");
        refresh(&pool, &[0; 32], "p1", None).await;
        assert_eq!(stored(&pool, "p1").await, first);

        commit(dir.path(), ICON, &picture(1024, 1024, [30, 30, 200, 255]));
        refresh(&pool, &[0; 32], "p1", Some(("other", "abc"))).await;
        assert_eq!(stored(&pool, "p1").await, first);
        refresh(&pool, &[0; 32], "p1", None).await;
        assert_ne!(stored(&pool, "p1").await, first);
    }

    #[tokio::test]
    async fn a_failed_look_keeps_the_logo_and_waits_a_day() {
        let pool = pool().await;
        add_project(&pool, "p1", std::path::Path::new("/nowhere/at/all")).await;
        save(&pool, "p1", ProjectLogoSource::App, b"icon")
            .await
            .unwrap();
        refresh(&pool, &[0; 32], "p1", None).await;
        assert_eq!(stored(&pool, "p1").await.len(), 1);
        assert!(due(&pool, now_unix()).await.unwrap().is_empty());
        assert_eq!(due(&pool, now_unix() + DAY + 60).await.unwrap(), ["p1"]);
    }

    #[tokio::test]
    async fn what_an_old_source_held_is_not_kept() {
        let pool = pool().await;
        add_project(&pool, "p1", std::path::Path::new("/nowhere/at/all")).await;
        let seen = Seen {
            sha: "abc".into(),
            logo: Some((ProjectLogoSource::App, b"icon".to_vec())),
        };
        keep(&pool, "p1", "another-repository", Ok(seen))
            .await
            .unwrap();
        assert!(stored(&pool, "p1").await.is_empty());
        assert_eq!(due(&pool, now_unix()).await.unwrap(), ["p1"]);
    }

    /// A GitLab that has one repository: its files, by path, and a picture.
    async fn gitlab(files: Vec<(&'static str, Vec<u8>)>) -> String {
        use axum::Router;
        use axum::extract::Query;
        use axum::http::HeaderMap;
        use axum::routing::get;
        use std::collections::HashMap;

        let files = Arc::new(files);
        let listed = files.clone();
        let tree = move |headers: HeaderMap, Query(query): Query<HashMap<String, String>>| {
            let files = listed.clone();
            async move {
                assert_eq!(headers["private-token"], "secret");
                let below = &query["path"];
                let found = files
                    .iter()
                    .filter(|(path, _)| path.starts_with(below.as_str()))
                    .map(
                        |(path, _)| serde_json::json!({ "id": path, "path": path, "type": "blob" }),
                    )
                    .collect::<Vec<_>>();
                if found.is_empty() {
                    return Err(StatusCode::NOT_FOUND);
                }
                Ok(Json(found))
            }
        };
        let raw = move |Path(path): Path<String>| {
            let files = files.clone();
            async move {
                files
                    .iter()
                    .find(|(at, _)| *at == path)
                    .map(|(_, bytes)| bytes.clone())
                    .ok_or(StatusCode::NOT_FOUND)
            }
        };
        let picture = || async {
            (
                [(header::CONTENT_TYPE, "image/png")],
                picture(300, 300, [250, 120, 0, 255]),
            )
        };
        let app = Router::new()
            .route("/api/v4/projects/7/repository/tree", get(tree))
            .route("/api/v4/projects/7/repository/files/{path}/raw", get(raw))
            .route(
                "/api/v4/projects/7/repository/commits/{branch}",
                get(|| async { Json(serde_json::json!({ "id": "abc123" })) }),
            )
            .route("/api/v4/projects/7/avatar", get(picture));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        address
    }

    async fn gitlab_pool(host: &str) -> SqlitePool {
        let pool = pool().await;
        sqlx::query(
            "UPDATE integrations SET provider = 'gitlab', auth_mode = 'personal_token', host_url = ?1",
        )
        .bind(host)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO integration_credentials (id, integration_id, credential_type, encrypted_value, created_at, updated_at) \
             VALUES ('c1', 'i1', 'access_token', ?1, 0, 0)",
        )
        .bind(crate::crypto::encrypt("secret", &[0; 32]).unwrap())
        .execute(&pool)
        .await
        .unwrap();
        add_project(&pool, "p1", std::path::Path::new("7")).await;
        sqlx::query("UPDATE integration_repositories SET avatar_url = ?1")
            .bind(format!("{host}/uploads/-/system/project/avatar/7/logo.png"))
            .execute(&pool)
            .await
            .unwrap();
        pool
    }

    #[tokio::test]
    async fn gitlab_gives_the_icon_or_else_its_picture() {
        let host = gitlab(vec![
            ("README.md", b"hello".to_vec()),
            (ICON, picture(1024, 1024, [200, 30, 30, 255])),
        ])
        .await;
        let pool = gitlab_pool(&host).await;
        refresh(&pool, &[0; 32], "p1", None).await;
        assert_eq!(scan_error(&pool, "p1").await, None);
        assert_eq!(stored(&pool, "p1").await[0].0, "app");

        // An icon that is no picture, such as a Git LFS pointer, is passed over.
        let host = gitlab(vec![(ICON, b"version https://git-lfs".to_vec())]).await;
        let pool = gitlab_pool(&host).await;
        refresh(&pool, &[0; 32], "p1", None).await;
        assert_eq!(scan_error(&pool, "p1").await, None);
        assert_eq!(stored(&pool, "p1").await[0].0, "repository");
    }

    #[tokio::test]
    async fn an_uploaded_logo_wins_until_it_is_removed() {
        use base64::Engine as _;
        use serde_json::json;

        let daemon = crate::store::test_db::TestDaemon::start_with_setup(
            &[
                "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
                 VALUES ('owner', 'owner@example.com', 'owner', 'owner', 0, 0), \
                        ('dev', 'dev@example.com', 'dev', 'developer', 0, 0)",
                "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
                 VALUES ('p1', 'Kite', 'owner', 0, 0), ('p2', 'Coin', 'owner', 0, 0)",
                "INSERT INTO project_members (id, project_id, user_id, role, created_by, created_at, updated_at) \
                 VALUES ('m1', 'p1', 'dev', 'viewer', 'owner', 0, 0)",
            ],
            Some(None),
        )
        .await;
        for project in ["p1", "p2"] {
            save(&daemon.pool, project, ProjectLogoSource::App, b"icon")
                .await
                .unwrap();
        }
        let owner = daemon.session("owner").await;
        let dev = daemon.session("dev").await;
        let list = |token: String| {
            let daemon = &daemon;
            async move {
                let (status, body) = daemon
                    .request("GET", Some(&token), "/v1/project-logos", None)
                    .await;
                assert_eq!(status, 200, "{body}");
                body
            }
        };

        let seen = list(dev.clone()).await;
        assert_eq!(seen["logos"].as_array().unwrap().len(), 1);
        assert_eq!(seen["logos"][0]["project_id"], "p1");
        assert_eq!(seen["pending"], false);
        assert_eq!(
            list(owner.clone()).await["logos"].as_array().unwrap().len(),
            2
        );
        let (status, _) = daemon.request("GET", None, "/v1/project-logos", None).await;
        assert_eq!(status, 401);

        let upload = json!({
            "image_base64": base64::engine::general_purpose::STANDARD
                .encode(picture(300, 300, [1, 2, 3, 255])),
        });
        let path = "/v1/projects/p1/logo";
        let (status, _) = daemon
            .request("PUT", Some(&dev), path, Some(upload.clone()))
            .await;
        assert_eq!(status, 403);
        let (status, body) = daemon
            .request(
                "PUT",
                Some(&owner),
                path,
                Some(json!({ "image_base64": "PHN2Zy8+" })),
            )
            .await;
        assert_eq!((status, &body["code"]), (400, &json!("invalid_input")));
        let (status, saved) = daemon
            .request("PUT", Some(&owner), path, Some(upload))
            .await;
        assert_eq!(status, 200, "{saved}");
        assert_eq!(saved["source"], "custom");
        let seen = list(dev.clone()).await;
        assert_eq!(seen["logos"], json!([saved]));

        // The picture itself needs no session.
        let image = reqwest::get(format!("{}{}", daemon.base, saved["url"].as_str().unwrap()))
            .await
            .unwrap();
        assert_eq!(image.status(), 200);
        assert_eq!(image.headers()["content-type"], "image/png");
        let bytes = image.bytes().await.unwrap();
        assert_eq!(image::load_from_memory(&bytes).unwrap().width(), SIDE);

        let (status, _) = daemon.request("DELETE", Some(&owner), path, None).await;
        assert_eq!(status, 204);
        assert_eq!(list(dev).await["logos"][0]["source"], "app");
    }

    #[test]
    fn a_picture_is_kept_small_and_square() {
        let small =
            image::load_from_memory(&small_png(&picture(1000, 500, [9, 9, 9, 255])).unwrap())
                .unwrap()
                .to_rgba8();
        assert_eq!(small.dimensions(), (SIDE, SIDE));
        assert_eq!(small.get_pixel(0, 0).0[3], 0);
        assert_eq!(small.get_pixel(SIDE / 2, SIDE / 2).0, [9, 9, 9, 255]);

        // A margin nobody sees is cut off, and nothing but margin is no picture.
        let mut framed = RgbaImage::new(400, 400);
        let mark = RgbaImage::from_pixel(200, 200, image::Rgba([9, 9, 9, 255]));
        imageops::replace(&mut framed, &mark, 100, 100);
        let framed = without_margin(&framed.into()).unwrap();
        assert_eq!(framed.dimensions(), (200, 200));
        assert!(small_png(&picture(10, 10, [9, 9, 9, 0])).is_err());

        let tiny = image::load_from_memory(&small_png(&picture(48, 48, [1, 2, 3, 255])).unwrap());
        assert_eq!(tiny.unwrap().width(), 48);
    }

    #[test]
    fn what_is_no_picture_is_refused() {
        assert!(small_png(b"<svg xmlns='http://www.w3.org/2000/svg'/>").is_err());
        assert!(small_png(b"version https://git-lfs.github.com/spec/v1").is_err());
        assert!(small_png(&picture(MAX_SOURCE_SIDE + 1, 1, [0; 4])).is_err());
    }
}
