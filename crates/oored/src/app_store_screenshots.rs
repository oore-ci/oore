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
use std::time::Duration;

use anyhow::Context;
use md5::{Digest, Md5};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::AppState;
use crate::app_store_connect::{AppStoreConnect, AscError, AscResult};

/// Longest one monitor pass keeps sending, so other releases get their turn.
const PASS_LIMIT: Duration = Duration::from_secs(120);
/// How long a pass waits for Apple to process what it sent, which usually
/// takes seconds.
const PROCESSING_WAIT: Duration = Duration::from_secs(30);
const PROCESSING_POLL: Duration = Duration::from_secs(3);

const SETS: &str = "appScreenshotSets";
const SHOTS: &str = "appScreenshots";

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
            "The build's screenshots are no longer stored, so the version was not submitted. \
             Build again, or set them and submit the version in App Store Connect.",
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

/// How many of `shown` are already the first ones of `wanted`: sent whole,
/// the same files, in the same order.
fn kept(shown: &[Shown], wanted: &[Screenshot]) -> usize {
    shown
        .iter()
        .zip(wanted)
        .take_while(|(shown, wanted)| {
            matches!(shown.delivery.as_str(), "UPLOAD_COMPLETE" | "COMPLETE")
                && shown
                    .md5
                    .as_ref()
                    .is_some_and(|md5| md5.eq_ignore_ascii_case(&wanted.md5))
        })
        .count()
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

/// Makes the version's screenshots those of the build, for every language
/// and display the build has any for. The rest stays as it is.
pub(crate) async fn sync(
    asc: &AppStoreConnect<'_>,
    version_id: &str,
    screenshots: &Screenshots,
) -> AscResult<Progress> {
    let started = Instant::now();
    let localizations = asc.version_localizations(version_id).await?;
    let mut sent = Vec::new();
    for wanted in screenshots.all.chunk_by(|a, b| a.locale == b.locale) {
        let locale = &wanted[0].locale;
        let localization = match localizations.iter().find(|(known, _)| known == locale) {
            Some((_, id)) => id.clone(),
            None => {
                asc.create(
                    "App Store localization creation",
                    "appStoreVersionLocalizations",
                    json!({ "locale": locale }),
                    ("appStoreVersion", "appStoreVersions", version_id),
                )
                .await?
                .id
            }
        };
        let shown = sets_of(asc, &localization).await?;
        for wanted in wanted.chunk_by(|a, b| a.display_type == b.display_type) {
            let display_type = &wanted[0].display_type;
            let known = shown.iter().find(|set| set.display_type == *display_type);
            let (set, shots) = match known {
                Some(set) => (set.id.clone(), set.shots.as_slice()),
                None => {
                    let made = asc
                        .create(
                            "Screenshot set creation",
                            SETS,
                            json!({ "screenshotDisplayType": display_type }),
                            (
                                "appStoreVersionLocalization",
                                "appStoreVersionLocalizations",
                                &localization,
                            ),
                        )
                        .await?;
                    (made.id, [].as_slice())
                }
            };
            let keep = kept(shots, wanted);
            for old in &shots[keep..] {
                asc.delete("Screenshot removal", &format!("/v1/{SHOTS}/{}", old.id))
                    .await?;
            }
            for shot in &wanted[keep..] {
                if started.elapsed() > PASS_LIMIT {
                    return Ok(Progress::More);
                }
                send(asc, &set, screenshots, shot).await?;
            }
        }
        sent.push((localization, wanted));
    }
    wait_until_processed(asc, sent).await
}

/// Reserves a screenshot at the end of the set, sends its parts where Apple
/// says and commits it.
async fn send(
    asc: &AppStoreConnect<'_>,
    set: &str,
    screenshots: &Screenshots,
    shot: &Screenshot,
) -> AscResult<()> {
    let reserved = asc
        .create(
            "Screenshot reservation",
            SHOTS,
            json!({ "fileName": shot.file_name, "fileSize": shot.size }),
            ("appScreenshotSet", SETS, set),
        )
        .await?;
    let operations: Vec<UploadOperation> = serde_json::from_value(
        reserved.attributes["uploadOperations"].clone(),
    )
    .map_err(|error| AscError::new(format!("Screenshot reservation gave no upload: {error}")))?;
    for part in operations {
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

/// Waits until Apple has processed every screenshot of these languages. One
/// that failed is removed, so the next pass sends it again, and named with
/// Apple's reason.
async fn wait_until_processed(
    asc: &AppStoreConnect<'_>,
    mut waiting: Vec<(String, &[Screenshot])>,
) -> AscResult<Progress> {
    let started = Instant::now();
    loop {
        let mut still = Vec::new();
        for (localization, wanted) in waiting {
            let shown = sets_of(asc, &localization).await?;
            let mut done = true;
            for wanted in wanted.chunk_by(|a, b| a.display_type == b.display_type) {
                let display_type = &wanted[0].display_type;
                let shots = shown
                    .iter()
                    .find(|set| set.display_type == *display_type)
                    .map_or(&[][..], |set| set.shots.as_slice());
                if let Some(failed) = shots.iter().find(|shot| shot.delivery == "FAILED") {
                    asc.delete("Screenshot removal", &format!("/v1/{SHOTS}/{}", failed.id))
                        .await?;
                    let reason = if failed.errors.is_empty() {
                        "Apple gave no reason".to_string()
                    } else {
                        failed.errors.join("; ")
                    };
                    return Err(AscError::refused(format!(
                        "Apple could not process the screenshot {} for {} ({display_type}): {reason}",
                        failed.file_name, wanted[0].locale
                    )));
                }
                if shots.len() != wanted.len() || kept(shots, wanted) != wanted.len() {
                    // Someone changed the set meanwhile; compare again.
                    return Ok(Progress::More);
                }
                done &= shots.iter().all(|shot| shot.delivery == "COMPLETE");
            }
            if !done {
                still.push((localization, wanted));
            }
        }
        if still.is_empty() {
            return Ok(Progress::Done);
        }
        if started.elapsed() > PROCESSING_WAIT {
            return Err(AscError::new(
                "Apple is still processing the version's screenshots",
            ));
        }
        waiting = still;
        tokio::time::sleep(PROCESSING_POLL).await;
    }
}
