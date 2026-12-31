//! App Store screenshots from the repository. The runner checks them and
//! stores them with the build as one tar file (`<language>/<display>/<file>`
//! in store order); the monitor sets them on the App Store version before it
//! attaches the build, so a version with half its screenshots cannot be
//! submitted for review.
//!
//! Every pass compares with what App Store Connect has, so a pass that was
//! cut short is carried on by the next one, and screenshots that are already
//! there are not sent again.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use md5::{Digest, Md5};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::AppState;
use crate::app_store_connect::{AppStoreConnect, AscError, AscResult};
use crate::releases::release_lock;

/// Longest one monitor pass keeps sending, so other releases get their turn.
const PASS_LIMIT: Duration = Duration::from_secs(120);
/// How long a pass waits for Apple to process what it sent, which usually
/// takes seconds.
const PROCESSING_WAIT: Duration = Duration::from_secs(30);
const PROCESSING_POLL: Duration = Duration::from_secs(3);

const SETS: &str = "appScreenshotSets";
const SHOTS: &str = "appScreenshots";
/// How many screenshots Apple takes for one language and display.
const MOST_IN_A_SET: usize = 10;
/// More than any app has, so a damaged file cannot keep the monitor busy.
const MOST_SCREENSHOTS: usize = 20_000;

/// One screenshot of the build's file.
#[derive(Debug)]
struct Screenshot {
    locale: String,
    display_type: String,
    file_name: String,
    /// `sourceFileChecksum`, as App Store Connect keeps it.
    md5: String,
    offset: u64,
    size: u64,
}

/// A build's screenshots, read from its file as they are sent.
#[derive(Debug)]
pub(crate) struct Screenshots {
    file: File,
    all: Vec<Screenshot>,
}

/// Where setting the screenshots stands after a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Progress {
    /// App Store Connect shows exactly the build's screenshots.
    Done,
    /// The pass ran out of time; the next one carries on.
    More,
}

impl Screenshots {
    fn index(file: File) -> anyhow::Result<Self> {
        let mut archive = tar::Archive::new(file);
        let mut all = Vec::new();
        for entry in archive.entries()? {
            let mut entry = entry?;
            let path = entry.path()?.into_owned();
            anyhow::ensure!(all.len() < MOST_SCREENSHOTS, "too many screenshots");
            anyhow::ensure!(
                entry.size() <= oore_contract::MAX_APP_STORE_SCREENSHOT_BYTES,
                "{} is too large",
                path.display()
            );
            let parts: Vec<&str> = path.iter().filter_map(|part| part.to_str()).collect();
            let [locale, display_type, file_name] = parts[..] else {
                anyhow::bail!("unexpected entry {}", path.display());
            };
            let mut hasher = Md5::new();
            let mut buffer = vec![0; 256 * 1024];
            let mut size = 0;
            loop {
                let read = entry.read(&mut buffer)?;
                if read == 0 {
                    break;
                }
                hasher.update(&buffer[..read]);
                size += read as u64;
            }
            anyhow::ensure!(size == entry.size(), "{} is cut short", path.display());
            all.push(Screenshot {
                locale: locale.to_string(),
                display_type: display_type.to_string(),
                file_name: file_name.to_string(),
                md5: hex::encode(hasher.finalize()),
                offset: entry.raw_file_position(),
                size,
            });
        }
        Ok(Self {
            file: archive.into_inner(),
            all,
        })
    }

    fn read(&self, offset: u64, length: u64) -> std::io::Result<Vec<u8>> {
        let mut file = &self.file;
        file.seek(SeekFrom::Start(offset))?;
        let mut bytes = Vec::new();
        file.take(length).read_to_end(&mut bytes)?;
        if bytes.len() as u64 != length {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok(bytes)
    }
}

/// The screenshots the release's build carries, if any.
pub(crate) async fn of_release(
    state: &AppState,
    release_id: &str,
) -> AscResult<Option<Screenshots>> {
    let stored: Option<String> = sqlx::query_scalar(
        "SELECT a.file_path FROM artifacts a
         JOIN releases r ON r.build_id = a.build_id
         WHERE r.id = ?1 AND a.artifact_type = 'generic'
           AND a.state = 'available'
           AND json_extract(a.metadata, '$.kind') = ?2
         ORDER BY a.created_at DESC, a.rowid DESC LIMIT 1",
    )
    .bind(release_id)
    .bind(oore_contract::APP_STORE_SCREENSHOTS_KIND)
    .fetch_optional(&state.db)
    .await
    .map_err(|error| AscError::new(format!("the build's screenshots: {error}")))?;
    let Some(path) = stored else {
        return Ok(None);
    };
    let storage = state.storage.read().await.clone();
    let opened = storage
        .open_object(&path)
        .await
        .map_err(|error| AscError::new(format!("the build's screenshots: {error:#}")))?;
    let Some(file) = opened else {
        return Err(AscError::refused(
            "The build's screenshots are no longer stored. Build again.",
        ));
    };
    tokio::task::spawn_blocking(move || Screenshots::index(file))
        .await
        .map_err(anyhow::Error::from)
        .flatten()
        .context("the build's screenshots could not be read")
        .map(Some)
        .map_err(|error| AscError::refused(format!("{error:#}")))
}

/// The version whose screenshots a release sets. While a set is half
/// changed the database says so, and [`check_whole`] keeps the version out of
/// review, whichever release or person asks.
pub(crate) struct Version<'a> {
    pub(crate) pool: &'a SqlitePool,
    pub(crate) id: &'a str,
    pub(crate) release_id: &'a str,
}

impl Version<'_> {
    async fn begin(&self, set: &Screenshot) -> AscResult<()> {
        sqlx::query(
            "INSERT INTO app_store_screenshot_changes
               (asc_version_id, locale, display_type, release_id)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT DO UPDATE SET release_id = excluded.release_id",
        )
        .bind(self.id)
        .bind(&set.locale)
        .bind(&set.display_type)
        .bind(self.release_id)
        .execute(self.pool)
        .await
        .map(|_| ())
        .map_err(not_recorded)
    }

    async fn finish(&self, set: &Screenshot) -> AscResult<()> {
        sqlx::query(
            "DELETE FROM app_store_screenshot_changes
             WHERE asc_version_id = ?1 AND locale = ?2 AND display_type = ?3",
        )
        .bind(self.id)
        .bind(&set.locale)
        .bind(&set.display_type)
        .execute(self.pool)
        .await
        .map(|_| ())
        .map_err(not_recorded)
    }
}

fn not_recorded(error: sqlx::Error) -> AscError {
    AscError::new(format!("Oore's record of changed screenshots: {error}"))
}

/// Held while a version's screenshots are changed, and while it is submitted.
pub(crate) fn version_lock(version_id: &str) -> Arc<Mutex<()>> {
    release_lock(&format!("app-store-version:{version_id}"))
}

/// Refuses a version with screenshots that are half changed.
pub(crate) async fn check_whole(pool: &SqlitePool, version_id: &str) -> AscResult<()> {
    let open: Option<(String, Option<String>, Option<i64>)> = sqlx::query_as(
        "SELECT c.locale, r.version_name, r.version_code
         FROM app_store_screenshot_changes c LEFT JOIN releases r ON r.id = c.release_id
         WHERE c.asc_version_id = ?1 LIMIT 1",
    )
    .bind(version_id)
    .fetch_optional(pool)
    .await
    .map_err(not_recorded)?;
    let Some((locale, version, build)) = open else {
        return Ok(());
    };
    let release = match (version, build) {
        (Some(version), Some(build)) => format!("the release of {version} ({build})"),
        _ => "a release that was deleted".to_string(),
    };
    Err(AscError::refused(format!(
        "Not submitted: the {locale} screenshots are only half replaced by {release}. \
         Retry that release, build again with {locale} screenshots, or set them and submit the version in App Store Connect."
    )))
}

/// What App Store Connect has for one screenshot.
#[derive(Debug)]
struct Shown {
    id: String,
    file_name: String,
    md5: Option<String>,
    delivery: String,
    errors: Vec<String>,
}

/// One screenshot set of a language, with its screenshots in store order.
#[derive(Debug)]
struct ShownSet {
    id: String,
    display_type: String,
    shots: Vec<Shown>,
}

/// Reads a list of sets that came with its screenshots (`include`).
fn shown_sets(document: &Value) -> Vec<ShownSet> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
    let included = list(&document["included"]);
    let shot = |id: &Value| {
        let found = included
            .iter()
            .find(|one| one["type"] == SHOTS && one["id"] == *id)?;
        let attributes = &found["attributes"];
        let delivery = &attributes["assetDeliveryState"];
        Some(Shown {
            id: text(id),
            file_name: text(&attributes["fileName"]),
            md5: attributes["sourceFileChecksum"]
                .as_str()
                .map(str::to_string),
            delivery: text(&delivery["state"]),
            errors: list(&delivery["errors"])
                .iter()
                .filter_map(|error| error["description"].as_str().or(error["code"].as_str()))
                .map(str::to_string)
                .collect(),
        })
    };
    list(&document["data"])
        .iter()
        .map(|set| ShownSet {
            id: text(&set["id"]),
            display_type: text(&set["attributes"]["screenshotDisplayType"]),
            shots: list(&set["relationships"][SHOTS]["data"])
                .iter()
                .filter_map(|linked| shot(&linked["id"]))
                .collect(),
        })
        .collect()
}

async fn sets_of(asc: &AppStoreConnect<'_>, localization: &str) -> AscResult<Vec<ShownSet>> {
    let document: Value = asc
        .get(
            "Screenshots lookup",
            &format!("/v1/appStoreVersionLocalizations/{localization}/{SETS}"),
            &[
                ("include", SHOTS),
                ("limit", "50"),
                ("limit[appScreenshots]", "50"),
            ],
        )
        .await?;
    Ok(shown_sets(&document))
}

/// Which of `shown` are already the wanted pictures, sent whole: for each
/// wanted one its place in `shown`.
fn matched(shown: &[Shown], wanted: &[Screenshot]) -> Vec<Option<usize>> {
    let mut free: Vec<usize> = (0..shown.len())
        .filter(|&at| matches!(shown[at].delivery.as_str(), "UPLOAD_COMPLETE" | "COMPLETE"))
        .collect();
    wanted
        .iter()
        .map(|wanted| {
            let found = free.iter().position(|&at| {
                shown[at]
                    .md5
                    .as_ref()
                    .is_some_and(|md5| md5.eq_ignore_ascii_case(&wanted.md5))
            })?;
            Some(free.remove(found))
        })
        .collect()
}

/// One entry of a reserved screenshot's `uploadOperations`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadOperation {
    method: String,
    url: String,
    length: u64,
    offset: u64,
    #[serde(default)]
    request_headers: Vec<UploadHeader>,
}

#[derive(Debug, Deserialize)]
struct UploadHeader {
    name: String,
    value: String,
}

/// A screenshot App Store Connect has a place for and still needs the file of.
struct Reserved<'a> {
    id: String,
    operations: Vec<UploadOperation>,
    shot: &'a Screenshot,
}

/// The screenshots a set must end up with, in store order.
struct Target<'a> {
    localization: String,
    set: String,
    wanted: &'a [Screenshot],
    ids: Vec<String>,
    /// Whether Apple has them in another order until the last file is sent.
    reorder: bool,
}

/// Makes the version's screenshots those of the build, for every language
/// and display the build has any for. The rest stays as it is.
///
/// Every missing screenshot gets its place before any file is sent, and Apple
/// refuses to review a version with a place that is not filled. A set that is
/// full or only loses screenshots has no such place, so Oore also keeps a
/// record, see [`Version`].
pub(crate) async fn sync(
    asc: &AppStoreConnect<'_>,
    version: &Version<'_>,
    screenshots: &Screenshots,
) -> AscResult<Progress> {
    let started = Instant::now();
    let localizations = asc.version_localizations(version.id).await?;
    let mut targets = Vec::new();
    let mut missing = Vec::new();
    for wanted in screenshots.all.chunk_by(|a, b| a.locale == b.locale) {
        let locale = &wanted[0].locale;
        let localization = match localizations.iter().find(|(known, _)| known == locale) {
            Some((_, id)) => id.clone(),
            None => {
                asc.create(
                    "App Store localization creation",
                    "appStoreVersionLocalizations",
                    json!({ "locale": locale }),
                    ("appStoreVersion", "appStoreVersions", version.id),
                )
                .await?
                .id
            }
        };
        let shown = sets_of(asc, &localization).await?;
        for wanted in wanted.chunk_by(|a, b| a.display_type == b.display_type) {
            let known = shown
                .iter()
                .find(|set| set.display_type == wanted[0].display_type);
            targets.push(arrange(asc, version, &localization, known, wanted, &mut missing).await?);
        }
    }
    for reserved in missing {
        if started.elapsed() > PASS_LIMIT {
            return Ok(Progress::More);
        }
        send(asc, screenshots, reserved).await?;
    }
    for target in targets.iter().filter(|target| target.reorder) {
        let set = (SETS, target.set.as_str());
        asc.replace_links("Screenshot order", set, SHOTS, &target.ids)
            .await?;
    }
    let sets: Vec<&Screenshot> = targets.iter().map(|target| &target.wanted[0]).collect();
    wait_until_processed(asc, targets).await?;
    for set in sets {
        version.finish(set).await?;
    }
    Ok(Progress::Done)
}

/// Gives every wanted screenshot its place in the set and removes the ones
/// that are not wanted. Adds to `missing` those whose file is still to be sent.
async fn arrange<'a>(
    asc: &AppStoreConnect<'_>,
    version: &Version<'_>,
    localization: &str,
    known: Option<&ShownSet>,
    wanted: &'a [Screenshot],
    missing: &mut Vec<Reserved<'a>>,
) -> AscResult<Target<'a>> {
    let same = known.is_some_and(|set| {
        let kept = matched(&set.shots, wanted);
        kept.len() == set.shots.len() && kept.iter().copied().eq((0..kept.len()).map(Some))
    });
    if !same {
        version.begin(&wanted[0]).await?;
    }
    let (set, shots) = match known {
        Some(set) => (set.id.clone(), set.shots.as_slice()),
        None => {
            let made = asc
                .create(
                    "Screenshot set creation",
                    SETS,
                    json!({ "screenshotDisplayType": wanted[0].display_type }),
                    (
                        "appStoreVersionLocalization",
                        "appStoreVersionLocalizations",
                        localization,
                    ),
                )
                .await?;
            (made.id, [].as_slice())
        }
    };
    let matched = matched(shots, wanted);
    let mut unwanted = (0..shots.len())
        .filter(|at| !matched.contains(&Some(*at)))
        .map(|at| &shots[at].id);
    let mut order: Vec<String> = shots
        .iter()
        .enumerate()
        .filter(|(at, _)| matched.contains(&Some(*at)))
        .map(|(_, shot)| shot.id.clone())
        .collect();
    let mut count = shots.len();
    let mut ids = Vec::new();
    for (shot, place) in wanted.iter().zip(&matched) {
        if let Some(at) = place {
            ids.push(shots[*at].id.clone());
            continue;
        }
        if count >= MOST_IN_A_SET
            && let Some(old) = unwanted.next()
        {
            remove(asc, old).await?;
            count -= 1;
        }
        let reserved = reserve(asc, &set, shot).await?;
        count += 1;
        ids.push(reserved.id.clone());
        order.push(reserved.id.clone());
        missing.push(reserved);
    }
    for old in unwanted {
        remove(asc, old).await?;
    }
    Ok(Target {
        localization: localization.to_string(),
        set,
        wanted,
        reorder: order != ids,
        ids,
    })
}

async fn remove(asc: &AppStoreConnect<'_>, id: &str) -> AscResult<()> {
    asc.delete("Screenshot removal", &format!("/v1/{SHOTS}/{id}"))
        .await
}

async fn reserve<'a>(
    asc: &AppStoreConnect<'_>,
    set: &str,
    shot: &'a Screenshot,
) -> AscResult<Reserved<'a>> {
    let reserved = asc
        .create(
            "Screenshot reservation",
            SHOTS,
            json!({ "fileName": shot.file_name, "fileSize": shot.size }),
            ("appScreenshotSet", SETS, set),
        )
        .await?;
    let operations = serde_json::from_value(reserved.attributes["uploadOperations"].clone())
        .map_err(|error| {
            AscError::new(format!("Screenshot reservation gave no upload: {error}"))
        })?;
    Ok(Reserved {
        id: reserved.id,
        operations,
        shot,
    })
}

/// Sends the parts of a reserved screenshot where Apple says and commits it.
async fn send(
    asc: &AppStoreConnect<'_>,
    screenshots: &Screenshots,
    reserved: Reserved<'_>,
) -> AscResult<()> {
    let shot = reserved.shot;
    for part in reserved.operations {
        if part
            .offset
            .checked_add(part.length)
            .is_none_or(|end| end > shot.size)
        {
            return Err(AscError::new(
                "Screenshot reservation asked for bytes outside the file",
            ));
        }
        let bytes = screenshots
            .read(shot.offset + part.offset, part.length)
            .map_err(|error| AscError::new(format!("the build's screenshots: {error}")))?;
        let headers = part
            .request_headers
            .into_iter()
            .map(|header| (header.name, header.value));
        asc.send_part(&part.method, &part.url, headers, bytes)
            .await?;
    }
    asc.patch_attributes(
        "Screenshot commit",
        SHOTS,
        &reserved.id,
        json!({ "uploaded": true, "sourceFileChecksum": shot.md5 }),
    )
    .await
}

/// Waits until Apple has processed every screenshot. One that failed is named
/// with Apple's reason and stays, which keeps the version out of review until
/// the next pass replaces it.
async fn wait_until_processed(
    asc: &AppStoreConnect<'_>,
    mut waiting: Vec<Target<'_>>,
) -> AscResult<()> {
    let started = Instant::now();
    loop {
        let mut still = Vec::new();
        for language in waiting.chunk_by(|a, b| a.localization == b.localization) {
            let shown = sets_of(asc, &language[0].localization).await?;
            for target in language {
                let Screenshot {
                    locale,
                    display_type,
                    ..
                } = &target.wanted[0];
                let shots = shown
                    .iter()
                    .find(|set| set.display_type == *display_type)
                    .map_or(&[][..], |set| set.shots.as_slice());
                if let Some(failed) = shots.iter().find(|shot| shot.delivery == "FAILED") {
                    let reason = if failed.errors.is_empty() {
                        "Apple gave no reason".to_string()
                    } else {
                        failed.errors.join("; ")
                    };
                    return Err(AscError::refused(format!(
                        "Apple could not process the screenshot {} for {locale} ({display_type}): {reason}",
                        failed.file_name
                    )));
                }
                if !shots.iter().map(|shot| &shot.id).eq(&target.ids) {
                    return Err(AscError::new(format!(
                        "The screenshots for {locale} ({display_type}) changed in App Store Connect while Oore set them"
                    )));
                }
                if shots.iter().any(|shot| shot.delivery != "COMPLETE") {
                    still.push(target.localization.clone());
                }
            }
        }
        waiting.retain(|target| still.contains(&target.localization));
        if waiting.is_empty() {
            return Ok(());
        }
        if started.elapsed() > PROCESSING_WAIT {
            return Err(AscError::new(
                "Apple is still processing the version's screenshots",
            ));
        }
        tokio::time::sleep(PROCESSING_POLL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_deleted_release_leaves_its_half_changed_set_on_record() {
        let pool =
            crate::store::test_db::pool_with_sql(&["INSERT INTO app_store_screenshot_changes
               (asc_version_id, locale, display_type, release_id)
             VALUES ('v1', 'en-US', 'APP_IPHONE_67', 'deleted')"])
            .await;
        let refused = check_whole(&pool, "v1").await.unwrap_err().to_string();
        assert!(refused.contains("a release that was deleted"), "{refused}");
        check_whole(&pool, "v2").await.unwrap();
    }
}
