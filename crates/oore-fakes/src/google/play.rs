//! Google Play publishing: the `edits` methods of the Android Publisher API
//! v3, written from its reference and discovery document:
//!
//! - <https://developers.google.com/android-publisher/api-ref/rest>
//! - <https://androidpublisher.googleapis.com/$discovery/rest?version=v3>
//! - <https://developers.google.com/android-publisher/edits> (edits are
//!   transactions)
//! - <https://developers.google.com/android-publisher/tracks> (tracks,
//!   release statuses, staged rollouts)
//! - <https://developers.google.com/android-publisher/upload> (uploads)
//!
//! Served: `edits` insert, get, delete, validate and commit; bundles upload
//! (`uploadType=media` only) and list; deobfuscation file upload; tracks get,
//! list, update and patch; images list, upload and deleteall; listings get,
//! list, update, patch, delete and
//! delete all.
//!
//! The reference gives the shapes and the rules, and almost none of the
//! refusals' wording. A message marked "Not documented" below is the one
//! Google is widely reported to send, or a plain sentence where none is
//! known. Tests should rely on the status, not on such a message.

pub mod bundle;

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Map, Value, json};

use super::oauth::{Accounts, Caller};
use crate::common::{Shared, header_text, json};

pub use bundle::{tiny_bundle, tiny_bundle_named};

pub const PUBLISHER_SCOPE: &str = "https://www.googleapis.com/auth/androidpublisher";
/// Not documented: how long an edit lives. `AppEdit.expiryTimeSeconds` says
/// only that it expires.
pub const EDIT_LIFE_SECS: i64 = 3600;
/// The tracks every app has. The tracks guide calls the internal testing
/// track `qa`; the name the API is known by is `internal`. The stand-in
/// takes both and answers with `internal`.
const DEFAULT_TRACKS: [&str; 4] = ["production", "beta", "alpha", "internal"];
/// <https://developers.google.com/android-publisher/tracks#ff-track-name>
const FORM_FACTORS: [&str; 5] = [
    "automotive",
    "wear",
    "tv",
    "android_xr",
    "google_play_games_pc",
];
/// Play Console's limits, from
/// <https://support.google.com/googleplay/android-developer/answer/9859152>
/// (listing) and the release notes box of a release (500 per language).
const MAX_RELEASE_NOTES_CHARS: usize = 500;
const MAX_TITLE_CHARS: usize = 30;
const MAX_SHORT_DESCRIPTION_CHARS: usize = 80;
const MAX_FULL_DESCRIPTION_CHARS: usize = 4000;

/// `TrackRelease.status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Draft,
    InProgress,
    Halted,
    Completed,
}

impl Status {
    fn wire(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::InProgress => "inProgress",
            Self::Halted => "halted",
            Self::Completed => "completed",
        }
    }
}

/// A release on a track.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub name: Option<String>,
    pub version_codes: Vec<i64>,
    pub status: Status,
    pub user_fraction: Option<f64>,
    /// Language and text.
    pub release_notes: Vec<(String, String)>,
    pub in_app_update_priority: Option<i64>,
    pub country_targeting: Option<Value>,
}

impl Release {
    /// A release of `version_codes` with `status` and nothing else set.
    pub fn new(status: Status, version_codes: &[i64]) -> Self {
        Self {
            name: None,
            version_codes: version_codes.to_vec(),
            status,
            user_fraction: None,
            release_notes: Vec::new(),
            in_app_update_priority: None,
            country_targeting: None,
        }
    }

    /// A staged rollout to `fraction` of the users.
    pub fn staged(version_code: i64, fraction: f64) -> Self {
        Self {
            user_fraction: Some(fraction),
            ..Self::new(Status::InProgress, &[version_code])
        }
    }

    /// int64 fields are strings in Google's JSON, so version codes are.
    fn wire(&self) -> Value {
        let mut out = Map::new();
        if let Some(name) = &self.name {
            out.insert("name".into(), json!(name));
        }
        let codes: Vec<String> = self.version_codes.iter().map(i64::to_string).collect();
        if !codes.is_empty() {
            out.insert("versionCodes".into(), json!(codes));
        }
        if !self.release_notes.is_empty() {
            let notes: Vec<Value> = self
                .release_notes
                .iter()
                .map(|(language, text)| json!({ "language": language, "text": text }))
                .collect();
            out.insert("releaseNotes".into(), json!(notes));
        }
        out.insert("status".into(), json!(self.status.wire()));
        if let Some(fraction) = self.user_fraction {
            out.insert("userFraction".into(), json!(fraction));
        }
        if let Some(priority) = self.in_app_update_priority {
            out.insert("inAppUpdatePriority".into(), json!(priority));
        }
        if let Some(targeting) = &self.country_targeting {
            out.insert("countryTargeting".into(), targeting.clone());
        }
        Value::Object(out)
    }
}

/// An uploaded bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub version_code: i64,
    pub version_name: Option<String>,
    pub sha1: String,
    pub sha256: String,
    pub bytes: usize,
}

impl Bundle {
    /// `versionCode` is an int32 here, so a number, unlike a release's.
    fn wire(&self) -> Value {
        json!({ "versionCode": self.version_code, "sha1": self.sha1, "sha256": self.sha256 })
    }
}

/// One language of the store listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    pub language: String,
    pub title: Option<String>,
    pub short_description: Option<String>,
    pub full_description: Option<String>,
    pub video: Option<String>,
}

impl Listing {
    fn wire(&self) -> Value {
        let mut out = Map::new();
        out.insert("language".into(), json!(self.language));
        for (name, value) in [
            ("title", &self.title),
            ("fullDescription", &self.full_description),
            ("shortDescription", &self.short_description),
            ("video", &self.video),
        ] {
            if let Some(value) = value {
                out.insert(name.into(), json!(value));
            }
        }
        Value::Object(out)
    }
}

/// A picture of the store listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub id: String,
    pub sha256: String,
    sha1: String,
}

impl Image {
    fn wire(&self) -> Value {
        json!({
            "id": self.id,
            "url": format!("https://play-lh.googleusercontent.com/stand-in/{}", self.id),
            "sha1": self.sha1,
            "sha256": self.sha256,
        })
    }
}

/// A deobfuscation file attached to a version code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    pub version_code: i64,
    /// `proguard` or `nativeCode`.
    pub kind: String,
    pub bytes: usize,
}

/// A committed edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    pub edit_id: String,
    /// The service account that committed it.
    pub by: String,
    /// `false` where the commit carried `changesNotSentForReview=true`: the
    /// changes wait in Play Console for someone to send them.
    pub sent_for_review: bool,
}

/// What an edit copies from the app and puts back on commit.
#[derive(Debug, Clone, Default)]
struct Content {
    bundles: Vec<Bundle>,
    tracks: BTreeMap<String, Vec<Release>>,
    listings: BTreeMap<String, Listing>,
    /// By language and `AppImageType`.
    images: BTreeMap<(String, String), Vec<Image>>,
    images_made: u64,
    mappings: Vec<Mapping>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditState {
    Open,
    Committed,
    Deleted,
    /// Another edit was committed, the app changed in Play Console, or its
    /// owner opened a newer edit.
    Invalidated,
}

#[derive(Debug, Clone)]
struct Edit {
    owner: String,
    expires_at: i64,
    state: EditState,
    content: Content,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    /// "View app information" only: enough to read, not to release.
    View,
    Release,
}

#[derive(Debug)]
struct App {
    /// Never published: Play takes only draft releases for it.
    draft: bool,
    /// Play cannot send this app's changes for review by itself.
    manual_review: bool,
    changes_in_review: bool,
    live: Content,
    /// Every completed release that went live on each track, oldest first:
    /// what a halted completed release falls back to.
    published: BTreeMap<String, Vec<Release>>,
    access: HashMap<String, Access>,
    edits: HashMap<String, Edit>,
    commits: Vec<Commit>,
}

#[derive(Default)]
struct Inner {
    apps: HashMap<String, App>,
    edits_opened: u64,
    /// How many of the next calls are refused for quota.
    quota_refusals: u32,
}

/// The apps of a Play Console developer account.
#[derive(Clone)]
pub struct Play {
    shared: Shared,
    accounts: Accounts,
    inner: Arc<Mutex<Inner>>,
}

/// A refusal in the shape of Google's JSON errors, as in
/// <https://cloud.google.com/apis/design/errors#http_mapping>, with the
/// older `errors` list the Android Publisher API still sends.
pub(crate) fn refusal(code: u16, status: &str, reason: &str, message: &str) -> Response {
    json(
        code,
        json!({ "error": {
            "code": code,
            "message": message,
            "status": status,
            "errors": [{ "message": message, "domain": "global", "reason": reason }],
        }}),
    )
}

fn invalid(message: &str) -> Response {
    refusal(400, "INVALID_ARGUMENT", "badRequest", message)
}

/// Google's quota refusal:
/// <https://cloud.google.com/apis/design/errors#error_info>.
pub(crate) fn quota_refusal(service: &str) -> Response {
    let message = format!(
        "Quota exceeded for quota metric 'Queries' and limit 'Queries per minute' of service '{service}' for consumer 'project_number:100000000001'."
    );
    json(
        429,
        json!({ "error": {
            "code": 429,
            "message": message,
            "status": "RESOURCE_EXHAUSTED",
            "errors": [{ "message": message, "domain": "usageLimits", "reason": "rateLimitExceeded" }],
            "details": [{
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "RATE_LIMIT_EXCEEDED",
                "domain": "googleapis.com",
                "metadata": {
                    "service": service,
                    "consumer": "projects/100000000001",
                    "quota_metric": format!("{service}/default_requests"),
                    "quota_limit": "defaultPerMinutePerProject",
                    "quota_limit_value": "3000",
                    "quota_location": "global",
                },
            }],
        }}),
    )
}

fn permission_denied() -> Response {
    refusal(
        403,
        "PERMISSION_DENIED",
        "forbidden",
        "The caller does not have permission",
    )
}

/// The body as a JSON object. Google's parser takes an empty body as an
/// empty message.
fn object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(Map::new());
    }
    match serde_json::from_slice(body) {
        Ok(Value::Object(object)) => Ok(object),
        _ => Err(invalid("Invalid JSON payload received.")),
    }
}

/// Google refuses a field the message does not have.
fn known_fields(object: &Map<String, Value>, at: &str, known: &[&str]) -> Result<(), Response> {
    match object.keys().find(|name| !known.contains(&name.as_str())) {
        Some(name) => Err(invalid(&format!(
            "Invalid JSON payload received. Unknown name \"{name}\" at '{at}': Cannot find field."
        ))),
        None => Ok(()),
    }
}

fn text_field(
    object: &Map<String, Value>,
    name: &str,
    at: &str,
) -> Result<Option<String>, Response> {
    match object.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(other) => Err(invalid(&format!(
            "Invalid value at '{at}.{name}' (TYPE_STRING), {other}"
        ))),
    }
}

/// An int64 in Google's JSON: a string of digits, or a number.
fn int64(value: &Value) -> Option<i64> {
    match value {
        Value::String(text) => text.parse().ok(),
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

/// The track a path or body names: `qa` is the internal testing track, also
/// behind a form factor's prefix.
fn track_name(raw: &str) -> String {
    match raw.rsplit_once(':') {
        Some((prefix, "qa")) => format!("{prefix}:internal"),
        None if raw == "qa" => "internal".to_string(),
        _ => raw.to_string(),
    }
}

/// Reads one `TrackRelease` of an update and applies the rules its reference
/// states for single fields.
fn parse_release(value: &Value, at: &str, track: &str) -> Result<Release, Response> {
    let Value::Object(object) = value else {
        return Err(invalid(&format!("Invalid value at '{at}' (TrackRelease)")));
    };
    known_fields(
        object,
        at,
        &[
            "name",
            "versionCodes",
            "status",
            "userFraction",
            "countryTargeting",
            "releaseNotes",
            "inAppUpdatePriority",
        ],
    )?;
    let status = match object.get("status").and_then(Value::as_str) {
        Some("draft") => Status::Draft,
        Some("inProgress") => Status::InProgress,
        Some("halted") => Status::Halted,
        Some("completed") => Status::Completed,
        // Not documented: the wording for a release without a status.
        None | Some("statusUnspecified") => {
            return Err(invalid("Release status must be specified."));
        }
        Some(other) => {
            return Err(invalid(&format!(
                "Invalid value at '{at}.status' (type.googleapis.com/google.play.publishingapi.v3.TrackRelease.Status), \"{other}\""
            )));
        }
    };
    let mut version_codes = Vec::new();
    match object.get("versionCodes") {
        None | Some(Value::Null) => {}
        Some(Value::Array(codes)) => {
            for code in codes {
                version_codes.push(int64(code).ok_or_else(|| {
                    invalid(&format!(
                        "Invalid value at '{at}.versionCodes' (TYPE_INT64), {code}"
                    ))
                })?);
            }
        }
        Some(other) => {
            return Err(invalid(&format!(
                "Invalid value at '{at}.versionCodes' (TYPE_INT64), {other}"
            )));
        }
    }
    let user_fraction = match object.get("userFraction") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_f64().ok_or_else(|| {
            invalid(&format!(
                "Invalid value at '{at}.userFraction' (TYPE_DOUBLE), {value}"
            ))
        })?),
    };
    // "Fraction of users who are eligible for a staged release. 0 < fraction
    // < 1. Can only be set when status is "inProgress" or "halted"."
    match (status, user_fraction) {
        (Status::Draft | Status::Completed, Some(_)) => {
            return Err(invalid(
                "userFraction can only be set when status is inProgress or halted.",
            ));
        }
        (_, Some(fraction)) if !(fraction > 0.0 && fraction < 1.0) => {
            return Err(invalid(
                "userFraction must be greater than 0 and less than 1.",
            ));
        }
        // Not documented as a rule, but a release "served to a fraction of
        // users, determined by 'user_fraction'" has no meaning without one.
        (Status::InProgress, None) => {
            return Err(invalid(
                "A release with status inProgress must have a userFraction.",
            ));
        }
        _ => {}
    }
    let mut release_notes: Vec<(String, String)> = Vec::new();
    if let Some(notes) = object.get("releaseNotes").filter(|notes| !notes.is_null()) {
        let Value::Array(notes) = notes else {
            return Err(invalid(&format!(
                "Invalid value at '{at}.releaseNotes' (LocalizedText)"
            )));
        };
        for (index, note) in notes.iter().enumerate() {
            let at = format!("{at}.release_notes[{index}]");
            let Value::Object(note) = note else {
                return Err(invalid(&format!("Invalid value at '{at}' (LocalizedText)")));
            };
            known_fields(note, &at, &["language", "text"])?;
            let language = text_field(note, "language", &at)?.unwrap_or_default();
            let text = text_field(note, "text", &at)?.unwrap_or_default();
            if !is_language_tag(&language) {
                return Err(invalid(&format!(
                    "Invalid language code in release notes: \"{language}\"."
                )));
            }
            if text.chars().count() > MAX_RELEASE_NOTES_CHARS {
                return Err(invalid(&format!(
                    "Release notes are too long for language {language}: the limit is {MAX_RELEASE_NOTES_CHARS} characters."
                )));
            }
            if release_notes.iter().any(|(seen, _)| *seen == language) {
                return Err(invalid(&format!(
                    "Release notes have more than one text for language {language}."
                )));
            }
            release_notes.push((language, text));
        }
    }
    // "Can take values in the range [0, 5], with 5 the highest priority."
    let in_app_update_priority = match object.get("inAppUpdatePriority") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_i64() {
            Some(priority @ 0..=5) => Some(priority),
            _ => {
                return Err(invalid(
                    "inAppUpdatePriority must be between 0 and 5, inclusive.",
                ));
            }
        },
    };
    // "Note this is only allowed to be set for inProgress releases in the
    // production track."
    let country_targeting = object
        .get("countryTargeting")
        .filter(|targeting| !targeting.is_null())
        .cloned();
    if country_targeting.is_some() && (status != Status::InProgress || track != "production") {
        return Err(invalid(
            "countryTargeting is only allowed for inProgress releases in the production track.",
        ));
    }
    Ok(Release {
        name: text_field(object, "name", at)?,
        version_codes,
        status,
        user_fraction,
        release_notes,
        in_app_update_priority,
        country_targeting,
    })
}

/// A BCP-47 tag by its form, such as `en-US` or `zh-Hant-TW`.
fn is_language_tag(tag: &str) -> bool {
    let mut parts = tag.split('-');
    let primary = parts.next().unwrap_or_default();
    (2..=3).contains(&primary.len())
        && primary.chars().all(|c| c.is_ascii_alphabetic())
        && parts.all(|part| {
            (1..=8).contains(&part.len()) && part.chars().all(|c| c.is_ascii_alphanumeric())
        })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl Default for App {
    /// A published app with the usual tracks and nothing on them.
    fn default() -> Self {
        let mut live = Content::default();
        for track in DEFAULT_TRACKS {
            live.tracks.insert(track.to_string(), Vec::new());
        }
        Self {
            draft: false,
            manual_review: false,
            changes_in_review: false,
            live,
            published: BTreeMap::new(),
            access: HashMap::new(),
            edits: HashMap::new(),
            commits: Vec::new(),
        }
    }
}

impl App {
    /// "if anyone commits an edit or makes changes to an app through the
    /// Play Console, all other edits for the app (owned by any user) are
    /// invalidated."
    fn invalidate_open_edits(&mut self) {
        for edit in self.edits.values_mut() {
            if edit.state == EditState::Open {
                edit.state = EditState::Invalidated;
            }
        }
    }

    /// The name Play gives a release that has none: "generated from the
    /// APK's version_name. If the release contains multiple APKs, the name
    /// is generated from the date." The guide's examples read `2 (2.0)`.
    fn release_name(content: &Content, release: &Release, today: &str) -> String {
        match release.version_codes.as_slice() {
            [code] => {
                let version_name = content
                    .bundles
                    .iter()
                    .find(|bundle| bundle.version_code == *code)
                    .and_then(|bundle| bundle.version_name.clone());
                match version_name {
                    Some(name) => format!("{code} ({name})"),
                    None => code.to_string(),
                }
            }
            _ => today.to_string(),
        }
    }

    /// The completed release of `track` that serves again once the release
    /// of `halted_codes` is halted: "the previous "completed" release on the
    /// track that has been published and is not halted".
    fn fallback(&self, track: &str, halted_codes: &[i64]) -> Option<Release> {
        self.published
            .get(track)?
            .iter()
            .rev()
            .find(|release| release.version_codes != halted_codes)
            .cloned()
    }

    fn was_published(&self, track: &str, codes: &[i64]) -> bool {
        self.published
            .get(track)
            .is_some_and(|releases| releases.iter().any(|past| past.version_codes == codes))
    }

    /// What a commit of `content` would be refused for, apart from review.
    /// `edits.validate` answers the same.
    fn check(&self, content: &Content) -> Result<(), Response> {
        for (track, releases) in &content.tracks {
            let live = self.live.tracks.get(track).map_or(&[][..], Vec::as_slice);
            for release in releases {
                if live.contains(release) {
                    continue;
                }
                // Not documented in the reference. Google is widely reported
                // to answer an app that was never published with this.
                if self.draft && release.status != Status::Draft {
                    return Err(invalid(
                        "Only releases with status draft may be created on draft app.",
                    ));
                }
                let before = live
                    .iter()
                    .find(|before| before.version_codes == release.version_codes);
                let halts_completed = release.status == Status::Halted
                    && before.is_some_and(|before| before.status == Status::Completed);
                if halts_completed {
                    // "You cannot halt a "serving fallback release"."
                    let serves_as_fallback = live.iter().any(|other| {
                        other.status == Status::Halted
                            && self.was_published(track, &other.version_codes)
                    });
                    if serves_as_fallback {
                        return Err(refusal(
                            400,
                            "FAILED_PRECONDITION",
                            "failedPrecondition",
                            "Cannot halt a serving fallback release.",
                        ));
                    }
                    // "you can only halt a "completed" release on a track if
                    // there has already been one or more "completed" releases
                    // published on the track."
                    if self.fallback(track, &release.version_codes).is_none() {
                        return Err(refusal(
                            400,
                            "FAILED_PRECONDITION",
                            "failedPrecondition",
                            "Cannot halt a completed release: the track has no earlier completed release to serve instead.",
                        ));
                    }
                }
                // Not documented in the reference: Play Console refuses a
                // rollout that no user of the track's current release could
                // update to, and the API is reported to do the same.
                let rolls_out = matches!(release.status, Status::InProgress | Status::Completed);
                let highest = release.version_codes.iter().max();
                let serving = live
                    .iter()
                    .filter(|before| before.status == Status::Completed)
                    .filter_map(|before| before.version_codes.iter().max())
                    .max();
                if rolls_out
                    && before.is_none()
                    && let (Some(highest), Some(serving)) = (highest, serving)
                    && highest < serving
                {
                    return Err(invalid(&format!(
                        "Version code {highest} cannot be rolled out on track {track}: it is lower than version code {serving}, which the track serves now."
                    )));
                }
            }
        }
        Ok(())
    }

    /// Makes `content` the app's state, as a commit or Play Console does.
    fn publish(&mut self, mut content: Content, today: &str) {
        let names = content.clone();
        for (track, releases) in &mut content.tracks {
            let live = self.live.tracks.get(track).cloned().unwrap_or_default();
            for release in releases.iter_mut() {
                if release.name.is_none() {
                    release.name = Some(Self::release_name(&names, release, today));
                }
            }
            // "If you call GetTrack or ListTracks while a "completed" release
            // is halted, the "serving fallback release" will show up as the
            // completed release on the track".
            let halted_completed: Vec<Vec<i64>> = releases
                .iter()
                .filter(|release| release.status == Status::Halted)
                .filter(|release| {
                    live.iter().any(|before| {
                        before.version_codes == release.version_codes
                            && before.status == Status::Completed
                    })
                })
                .map(|release| release.version_codes.clone())
                .collect();
            for codes in halted_completed {
                if let Some(fallback) = self.fallback(track, &codes)
                    && !releases
                        .iter()
                        .any(|release| release.status == Status::Completed)
                {
                    releases.push(fallback);
                }
            }
            let published = self.published.entry(track.clone()).or_default();
            for release in releases.iter() {
                let known = published
                    .iter()
                    .any(|past| past.version_codes == release.version_codes);
                if release.status == Status::Completed && !known {
                    published.push(release.clone());
                }
            }
        }
        self.live = content;
    }
}

/// Puts `releases` on a track that holds `before`. A track keeps its
/// completed release when the update names none: by the reference a
/// completed release's "APKs are being served to all users, unless they are
/// eligible to APKs of a more recent release", so a staged, halted or draft
/// release sits beside it.
///
/// Not documented: the reference only says an update's releases are the
/// "desired changes". This is how `GetTrack` answers in the tracks guide's
/// own example, where a halted and a completed release share a track.
fn merge_releases(before: &[Release], mut releases: Vec<Release>) -> Vec<Release> {
    let names_completed = releases
        .iter()
        .any(|release| release.status == Status::Completed);
    if !names_completed {
        let kept = before.iter().find(|kept| {
            kept.status == Status::Completed
                && !releases.iter().any(|release| {
                    release
                        .version_codes
                        .iter()
                        .any(|code| kept.version_codes.contains(code))
                })
        });
        releases.extend(kept.cloned());
    }
    releases
}

impl Play {
    pub fn new(shared: &Shared, accounts: &Accounts) -> Self {
        Self {
            shared: shared.clone(),
            accounts: accounts.clone(),
            inner: Arc::default(),
        }
    }

    pub fn router(&self) -> Router {
        const APP: &str = "/androidpublisher/v3/applications/{package}";
        const UPLOAD: &str = "/upload/androidpublisher/v3/applications/{package}";
        Router::new()
            .route(&format!("{APP}/edits"), post(insert_edit))
            .route(
                &format!("{APP}/edits/{{edit}}"),
                get(get_edit).delete(delete_edit).post(act_on_edit),
            )
            .route(&format!("{APP}/edits/{{edit}}/bundles"), get(list_bundles))
            .route(&format!("{APP}/edits/{{edit}}/tracks"), get(list_tracks))
            .route(
                &format!("{APP}/edits/{{edit}}/tracks/{{track}}"),
                get(get_track).put(update_track).patch(update_track),
            )
            .route(
                &format!("{APP}/edits/{{edit}}/listings"),
                get(list_listings).delete(delete_listings),
            )
            .route(
                &format!("{APP}/edits/{{edit}}/listings/{{language}}"),
                get(get_listing)
                    .put(put_listing)
                    .patch(patch_listing)
                    .delete(delete_listing),
            )
            .route(
                &format!("{APP}/edits/{{edit}}/listings/{{language}}/{{image_type}}"),
                get(list_images).delete(delete_images),
            )
            .route(
                &format!("{UPLOAD}/edits/{{edit}}/listings/{{language}}/{{image_type}}"),
                post(upload_image),
            )
            .route(
                &format!("{UPLOAD}/edits/{{edit}}/bundles"),
                // Real bundles are tens of megabytes; axum stops at two.
                post(upload_bundle).layer(DefaultBodyLimit::max(200 * 1024 * 1024)),
            )
            .route(
                &format!("{UPLOAD}/edits/{{edit}}/apks/{{code}}/deobfuscationFiles/{{kind}}"),
                post(upload_mapping).layer(DefaultBodyLimit::max(200 * 1024 * 1024)),
            )
            .with_state(self.clone())
    }

    fn app_mut<T>(&self, package: &str, change: impl FnOnce(&mut App) -> T) -> T {
        let mut inner = self.inner.lock().unwrap();
        change(inner.apps.entry(package.to_string()).or_default())
    }

    fn today(&self) -> String {
        self.shared.clock.now_utc().format("%Y-%m-%d").to_string()
    }

    /// Adds a published app with the usual four tracks and nothing on them.
    /// No account may touch it until [`Play::grant`].
    pub fn add_app(&self, package: &str) {
        self.app_mut(package, |_| ());
    }

    /// Invites a service account to the app with release permission, as
    /// under Users and permissions in Play Console.
    pub fn grant(&self, email: &str, package: &str) {
        self.app_mut(package, |app| {
            app.access.insert(email.to_string(), Access::Release);
        });
    }

    /// Invites a service account that may only view the app: it can read
    /// through an edit and cannot upload, change or commit.
    pub fn grant_view_only(&self, email: &str, package: &str) {
        self.app_mut(package, |app| {
            app.access.insert(email.to_string(), Access::View);
        });
    }

    /// Removes the account from the app.
    pub fn revoke(&self, email: &str, package: &str) {
        self.app_mut(package, |app| {
            app.access.remove(email);
        });
    }

    /// A draft app was never published: Play takes only draft releases.
    pub fn set_draft_app(&self, package: &str, draft: bool) {
        self.app_mut(package, |app| app.draft = draft);
    }

    /// An app whose changes Play cannot send for review by itself: a commit
    /// must carry `changesNotSentForReview=true`.
    pub fn require_manual_review(&self, package: &str, required: bool) {
        self.app_mut(package, |app| app.manual_review = required);
    }

    /// Whether the app has changes in review, which a commit with
    /// `changesInReviewBehavior=ERROR_IF_IN_REVIEW` is refused for.
    pub fn set_changes_in_review(&self, package: &str, in_review: bool) {
        self.app_mut(package, |app| app.changes_in_review = in_review);
    }

    /// Adds a closed testing track with a custom name, or a form factor
    /// track such as `wear:production`.
    pub fn add_track(&self, package: &str, track: &str) {
        self.app_mut(package, |app| {
            app.live.tracks.entry(track_name(track)).or_default();
        });
    }

    /// Releases in Play Console, outside the API: puts `release` on `track`
    /// beside what the track keeps, with a bundle for each of its version
    /// codes. Like any change in Play Console, it invalidates open edits.
    pub fn console_release(&self, package: &str, track: &str, release: Release) {
        let today = self.today();
        self.app_mut(package, |app| {
            let mut content = app.live.clone();
            for code in &release.version_codes {
                if !content.bundles.iter().any(|b| b.version_code == *code) {
                    content.bundles.push(Bundle {
                        version_code: *code,
                        version_name: Some(format!("1.0.{code}")),
                        sha1: hex(&[0; 20]),
                        sha256: hex(&[0; 32]),
                        bytes: 0,
                    });
                }
            }
            let releases = content.tracks.entry(track_name(track)).or_default();
            *releases = merge_releases(releases, vec![release]);
            app.publish(content, &today);
            app.invalidate_open_edits();
        });
    }

    /// The live releases of a track: what was committed, never what an open
    /// edit holds.
    pub fn track(&self, package: &str, track: &str) -> Vec<Release> {
        self.app_mut(package, |app| {
            app.live
                .tracks
                .get(&track_name(track))
                .cloned()
                .unwrap_or_default()
        })
    }

    /// The live bundles of the app, in upload order.
    pub fn bundles(&self, package: &str) -> Vec<Bundle> {
        self.app_mut(package, |app| app.live.bundles.clone())
    }

    /// The deobfuscation files of the live bundles.
    pub fn mappings(&self, package: &str) -> Vec<Mapping> {
        self.app_mut(package, |app| app.live.mappings.clone())
    }

    /// The live store listing in `language`.
    pub fn listing(&self, package: &str, language: &str) -> Option<Listing> {
        self.app_mut(package, |app| app.live.listings.get(language).cloned())
    }

    /// The live pictures of one type in `language`, in the order shown.
    pub fn images(&self, package: &str, language: &str, image_type: &str) -> Vec<Image> {
        let key = (language.to_string(), image_type.to_string());
        self.app_mut(package, |app| {
            app.live.images.get(&key).cloned().unwrap_or_default()
        })
    }

    /// Every committed edit of the app, oldest first.
    pub fn committed_edits(&self, package: &str) -> Vec<Commit> {
        self.app_mut(package, |app| app.commits.clone())
    }

    /// The ids of the edits that are open and not expired.
    pub fn open_edits(&self, package: &str) -> Vec<String> {
        let now = self.shared.clock.now();
        self.app_mut(package, |app| {
            let mut open: Vec<String> = app
                .edits
                .iter()
                .filter(|(_, edit)| edit.state == EditState::Open && edit.expires_at > now)
                .map(|(id, _)| id.clone())
                .collect();
            open.sort();
            open
        })
    }

    /// Refuses the next `calls` publishing calls with 429
    /// `RESOURCE_EXHAUSTED`, as when the project's quota is used up.
    pub fn exhaust_quota(&self, calls: u32) {
        self.inner.lock().unwrap().quota_refusals = calls;
    }

    /// Runs `run` on the app for a caller with a live token who may access
    /// it. Answers 429 while the quota is exhausted, 401 or 403 for the
    /// token, 404 for a package Play does not know and 403 where the account
    /// is not invited to the app or lacks the permission.
    fn on_app<T>(
        &self,
        headers: &HeaderMap,
        package: &str,
        needs: Access,
        run: impl FnOnce(&mut App, &Caller, &mut u64) -> Result<T, Response>,
    ) -> Result<T, Response> {
        let caller = self.accounts.authorize(headers, &[PUBLISHER_SCOPE])?;
        let mut inner = self.inner.lock().unwrap();
        if inner.quota_refusals > 0 {
            inner.quota_refusals -= 1;
            return Err(quota_refusal("androidpublisher.googleapis.com"));
        }
        let Inner {
            apps, edits_opened, ..
        } = &mut *inner;
        let Some(app) = apps.get_mut(package) else {
            return Err(refusal(
                404,
                "NOT_FOUND",
                "applicationNotFound",
                &format!("Package not found: {package}."),
            ));
        };
        match app.access.get(&caller.email) {
            Some(Access::Release) => {}
            Some(Access::View) if needs == Access::View => {}
            _ => return Err(permission_denied()),
        }
        run(app, &caller, edits_opened)
    }

    /// Runs `run` on an edit that can still be used.
    ///
    /// Not documented: the statuses and wording for an edit that is unknown,
    /// expired, deleted, committed or invalidated. The edits guide says only
    /// that committing an invalid edit "will throw an exception and have no
    /// effect".
    fn on_edit<T>(
        &self,
        headers: &HeaderMap,
        package: &str,
        edit_id: &str,
        needs: Access,
        run: impl FnOnce(&mut App, &mut Edit, &Caller) -> Result<T, Response>,
    ) -> Result<T, Response> {
        let now = self.shared.clock.now();
        self.on_app(headers, package, needs, |app, caller, _| {
            let Some(mut edit) = app.edits.remove(edit_id) else {
                return Err(refusal(
                    404,
                    "NOT_FOUND",
                    "editNotFound",
                    &format!("Edit not found: {edit_id}."),
                ));
            };
            let unusable = match edit.state {
                EditState::Committed => Some((
                    "editAlreadyCommitted",
                    "This Edit has already been committed.",
                )),
                EditState::Deleted => Some(("editDeleted", "This Edit has been deleted.")),
                EditState::Invalidated => Some((
                    "editInvalid",
                    "This Edit is no longer valid: the app changed or a newer edit was opened after it was created.",
                )),
                EditState::Open if edit.expires_at <= now => {
                    Some(("editExpired", "This Edit has expired."))
                }
                EditState::Open => None,
            };
            let result = match unusable {
                Some((reason, message)) => {
                    Err(refusal(400, "FAILED_PRECONDITION", reason, message))
                }
                None => run(app, &mut edit, caller),
            };
            app.edits.insert(edit_id.to_string(), edit);
            result
        })
    }
}

fn edit_wire(id: &str, edit: &Edit) -> Value {
    json!({ "id": id, "expiryTimeSeconds": edit.expires_at.to_string() })
}

fn answer(result: Result<Value, Response>) -> Response {
    match result {
        Ok(body) => json(200, body),
        Err(refusal) => refusal,
    }
}

type AppPath = Path<String>;
type EditPath = Path<(String, String)>;

/// `edits.insert`: "When you first create an edit, the edit is a copy of the
/// current deployed state of the app." And: "Each user may have only a
/// single edit open at a time. If you create a new edit, any existing edit
/// you may have open is invalidated."
///
/// Not documented: whether that is one edit for each app or one in all. The
/// stand-in invalidates the caller's other edit of the same app.
async fn insert_edit(
    State(play): State<Play>,
    Path(package): AppPath,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let now = play.shared.clock.now();
    answer(play.on_app(
        &headers,
        &package,
        Access::Release,
        |app, caller, opened| {
            known_fields(&object(&body)?, "resource", &["id", "expiryTimeSeconds"])?;
            for edit in app.edits.values_mut() {
                if edit.state == EditState::Open && edit.owner == caller.email {
                    edit.state = EditState::Invalidated;
                }
            }
            *opened += 1;
            let id = format!("{:020}", 4_200_000_000_000_000_000 + *opened);
            let edit = Edit {
                owner: caller.email.clone(),
                expires_at: now + EDIT_LIFE_SECS,
                state: EditState::Open,
                content: app.live.clone(),
            };
            let wire = edit_wire(&id, &edit);
            app.edits.insert(id, edit);
            Ok(wire)
        },
    ))
}

async fn get_edit(
    State(play): State<Play>,
    Path((package, edit)): EditPath,
    headers: HeaderMap,
) -> Response {
    answer(
        play.on_edit(&headers, &package, &edit, Access::View, |_, state, _| {
            Ok(edit_wire(&edit, state))
        }),
    )
}

/// `edits.delete`: "You can also abandon the edit at any time, discarding
/// the changes and leaving your app as it was." The answer has no body.
async fn delete_edit(
    State(play): State<Play>,
    Path((package, edit)): EditPath,
    headers: HeaderMap,
) -> Response {
    let deleted = play.on_edit(&headers, &package, &edit, Access::Release, |_, state, _| {
        state.state = EditState::Deleted;
        Ok(())
    });
    match deleted {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(refusal) => refusal,
    }
}

/// `edits.commit` and `edits.validate`, whose paths end in `:commit` and
/// `:validate`.
async fn act_on_edit(
    State(play): State<Play>,
    Path((package, edit_and_verb)): EditPath,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some((edit, verb)) = edit_and_verb.split_once(':') else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let commit = match verb {
        "commit" => true,
        "validate" => false,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let mut not_sent_for_review = false;
    let mut error_if_in_review = false;
    for (name, value) in &query {
        match (name.as_str(), value.as_str(), commit) {
            ("changesNotSentForReview", "true" | "false", true) => {
                not_sent_for_review = value == "true";
            }
            (
                "changesInReviewBehavior",
                "CHANGES_IN_REVIEW_BEHAVIOR_TYPE_UNSPECIFIED" | "CANCEL_IN_REVIEW_AND_SUBMIT",
                true,
            ) => {}
            ("changesInReviewBehavior", "ERROR_IF_IN_REVIEW", true) => error_if_in_review = true,
            // The parameters every Google API takes.
            ("alt" | "fields" | "key" | "prettyPrint" | "quotaUser", _, _) => {}
            _ => {
                return invalid(&format!(
                    "Invalid JSON payload received. Unknown name \"{name}\": Cannot bind query parameter."
                ));
            }
        }
    }
    let today = play.today();
    answer(play.on_edit(&headers, &package, edit, Access::Release, |app, state, caller| {
        // "The request body must be empty." An empty JSON object is the
        // empty message, and Google takes it.
        known_fields(&object(&body)?, "", &[])?;
        app.check(&state.content)?;
        if !commit {
            return Ok(edit_wire(edit, state));
        }
        // The sample of the commit reference, word for word. "Note that this
        // won't invalidate the edit."
        if error_if_in_review && app.changes_in_review {
            return Err(json(
                400,
                json!({ "error": {
                    "code": 400,
                    "message": "You already have changes in review. Cancel this review or wait for it to complete before you try again. See https://developers.google.com/android-publisher/api-ref/rest/v3/applications.tracks.releases",
                    "status": "FAILED_PRECONDITION",
                    "details": [{
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "CHANGES_ALREADY_IN_REVIEW",
                        "domain": "googleapis.com",
                        "metadata": {
                            "editId": edit,
                            "method": "edits.commit",
                            "service": "androidpublisher.googleapis.com",
                        },
                    }],
                }}),
            ));
        }
        // Not documented in the reference, which says of
        // `changesNotSentForReview` only what it does "when a rejection
        // happens". These are the two messages Google is widely reported to
        // send (fastlane, Gradle Play Publisher, Bitrise).
        if app.manual_review && !not_sent_for_review {
            return Err(invalid(
                "Changes cannot be sent for review automatically. Please set the query parameter changesNotSentForReview to true. Once committed, the changes in this edit can be sent for review from the Google Play Console UI.",
            ));
        }
        if !app.manual_review && not_sent_for_review {
            return Err(invalid(
                "Changes are sent for review automatically. The query parameter changesNotSentForReview must not be set.",
            ));
        }
        app.publish(state.content.clone(), &today);
        app.invalidate_open_edits();
        state.state = EditState::Committed;
        app.changes_in_review = !not_sent_for_review;
        app.commits.push(Commit {
            edit_id: edit.to_string(),
            by: caller.email.clone(),
            sent_for_review: !not_sent_for_review,
        });
        Ok(edit_wire(edit, state))
    }))
}

/// `edits.bundles.list`: "Lists all current Android App Bundles of the app
/// and edit."
async fn list_bundles(
    State(play): State<Play>,
    Path((package, edit)): EditPath,
    headers: HeaderMap,
) -> Response {
    answer(
        play.on_edit(&headers, &package, &edit, Access::View, |_, state, _| {
            let mut out = Map::new();
            out.insert("kind".into(), json!("androidpublisher#bundlesListResponse"));
            if !state.content.bundles.is_empty() {
                let bundles: Vec<Value> = state.content.bundles.iter().map(Bundle::wire).collect();
                out.insert("bundles".into(), json!(bundles));
            }
            Ok(Value::Object(out))
        }),
    )
}

/// What an upload must carry, by the upload guide: `uploadType=media` and a
/// `Content-Type` the method accepts: `accept` is a media type, or a prefix
/// such as `image/`. The stand-in does not serve resumable and multipart
/// uploads, and says so with a 501.
fn check_upload(
    query: &[(String, String)],
    headers: &HeaderMap,
    accept: &str,
) -> Result<(), Response> {
    let upload_type = query
        .iter()
        .find(|(name, _)| name == "uploadType" || name == "upload_protocol")
        .map(|(_, value)| value.as_str());
    match upload_type {
        Some("media" | "raw") => {}
        Some("resumable" | "multipart") => {
            return Err(refusal(
                501,
                "UNIMPLEMENTED",
                "notImplemented",
                "The stand-in serves uploadType=media only.",
            ));
        }
        _ => {
            return Err(invalid(
                "Uploads must be sent to the upload URL with the uploadType query parameter.",
            ));
        }
    }
    let content_type = header_text(headers, "content-type").unwrap_or_default();
    let media_type = content_type.split(';').next().unwrap_or_default().trim();
    if media_type != accept && !(accept.ends_with('/') && media_type.starts_with(accept)) {
        return Err(invalid(&format!(
            "Media type '{content_type}' is not supported. Valid media types: [{accept}]"
        )));
    }
    Ok(())
}

/// `edits.bundles.upload`. The answer's version code is the one in the
/// bundle's base module manifest.
///
/// Not documented: the refusals. A version code can be used once: Google is
/// widely reported to answer 403 "Version code N has already been used." A
/// bundle of another package and a file that is no bundle are refused with
/// 400 here.
async fn upload_bundle(
    State(play): State<Play>,
    Path((package, edit)): EditPath,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    answer(play.on_edit(&headers, &package, &edit, Access::Release, |_, state, _| {
        check_upload(&query, &headers, "application/octet-stream")?;
        let manifest = bundle::read_manifest(&body)
            .map_err(|problem| invalid(&format!("Invalid request - {problem}.")))?;
        if manifest.package != package {
            return Err(invalid(&format!(
                "The Android App Bundle's package name '{}' does not match the app's package name '{package}'.",
                manifest.package
            )));
        }
        let used = state
            .content
            .bundles
            .iter()
            .any(|bundle| bundle.version_code == manifest.version_code);
        if used {
            return Err(refusal(
                403,
                "PERMISSION_DENIED",
                "forbidden",
                &format!("Version code {} has already been used.", manifest.version_code),
            ));
        }
        let uploaded = Bundle {
            version_code: manifest.version_code,
            version_name: manifest.version_name,
            sha1: hex(ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &body).as_ref()),
            sha256: hex(ring::digest::digest(&ring::digest::SHA256, &body).as_ref()),
            bytes: body.len(),
        };
        let wire = uploaded.wire();
        state.content.bundles.push(uploaded);
        Ok(wire)
    }))
}

/// `edits.deobfuscationfiles.upload`: "Uploads a new deobfuscation file and
/// attaches to the specified APK."
async fn upload_mapping(
    State(play): State<Play>,
    Path((package, edit, code, kind)): Path<(String, String, String, String)>,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    answer(play.on_edit(&headers, &package, &edit, Access::Release, |_, state, _| {
        check_upload(&query, &headers, "application/octet-stream")?;
        if !matches!(kind.as_str(), "proguard" | "nativeCode") {
            return Err(invalid(&format!(
                "Invalid value at 'deobfuscation_file_type' (type.googleapis.com/google.play.publishingapi.v3.DeobfuscationFileType), \"{kind}\""
            )));
        }
        // The path parameter is an int32.
        let code: i64 = code.parse::<i32>().map(i64::from).map_err(|_| {
            invalid(&format!(
                "Invalid value at 'apk_version_code' (TYPE_INT32), \"{code}\""
            ))
        })?;
        // Not documented: the answer for a version code the edit lacks.
        if !state.content.bundles.iter().any(|b| b.version_code == code) {
            return Err(refusal(
                404,
                "NOT_FOUND",
                "notFound",
                &format!("No APK or bundle with version code {code} was found in this edit."),
            ));
        }
        state
            .content
            .mappings
            .retain(|mapping| !(mapping.version_code == code && mapping.kind == kind));
        state.content.mappings.push(Mapping {
            version_code: code,
            kind: kind.clone(),
            bytes: body.len(),
        });
        Ok(json!({ "deobfuscationFile": { "symbolType": kind } }))
    }))
}

fn track_wire(track: &str, releases: &[Release]) -> Value {
    let mut out = Map::new();
    out.insert("track".into(), json!(track));
    if !releases.is_empty() {
        let releases: Vec<Value> = releases.iter().map(Release::wire).collect();
        out.insert("releases".into(), json!(releases));
    }
    Value::Object(out)
}

/// Not documented: the wording for a track the app does not have.
fn no_such_track(track: &str) -> Response {
    refusal(
        404,
        "NOT_FOUND",
        "notFound",
        &format!("Track not found: {track}."),
    )
}

/// `edits.tracks.list`: "All tracks (including tracks with no releases)."
async fn list_tracks(
    State(play): State<Play>,
    Path((package, edit)): EditPath,
    headers: HeaderMap,
) -> Response {
    answer(
        play.on_edit(&headers, &package, &edit, Access::View, |_, state, _| {
            let tracks: Vec<Value> = state
                .content
                .tracks
                .iter()
                .map(|(track, releases)| track_wire(track, releases))
                .collect();
            Ok(json!({ "kind": "androidpublisher#tracksListResponse", "tracks": tracks }))
        }),
    )
}

async fn get_track(
    State(play): State<Play>,
    Path((package, edit, track)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let track = track_name(&track);
    answer(
        play.on_edit(
            &headers,
            &package,
            &edit,
            Access::View,
            |_, state, _| match state.content.tracks.get(&track) {
                Some(releases) => Ok(track_wire(&track, releases)),
                None => Err(no_such_track(&track)),
            },
        ),
    )
}

/// `edits.tracks.update` and `edits.tracks.patch`. The rules for single
/// fields are those of the `TrackRelease` reference; what the app's state
/// forbids is checked by validate and commit.
async fn update_track(
    State(play): State<Play>,
    Path((package, edit, track)): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let track = track_name(&track);
    answer(play.on_edit(&headers, &package, &edit, Access::Release, |_, state, _| {
        let body = object(&body)?;
        known_fields(&body, "resource", &["track", "releases"])?;
        let Some(before) = state.content.tracks.get(&track).cloned() else {
            return Err(no_such_track(&track));
        };
        let mut releases = Vec::new();
        match body.get("releases") {
            None | Some(Value::Null) => {}
            Some(Value::Array(wanted)) => {
                for (index, release) in wanted.iter().enumerate() {
                    let at = format!("resource.releases[{index}]");
                    releases.push(parse_release(release, &at, &track)?);
                }
            }
            Some(_) => return Err(invalid("Invalid value at 'resource.releases' (TrackRelease)")),
        }
        let mut seen: Vec<i64> = Vec::new();
        for release in &releases {
            for code in &release.version_codes {
                // Not documented: the wording of both refusals.
                if !state.content.bundles.iter().any(|b| b.version_code == *code) {
                    return Err(invalid(&format!(
                        "Version code {code} was not found: no APK or bundle with it was uploaded for this app."
                    )));
                }
                if seen.contains(code) {
                    return Err(invalid(&format!(
                        "Version code {code} appears in more than one release of the track."
                    )));
                }
                seen.push(*code);
            }
        }
        let form_factor = track
            .split_once(':')
            .is_some_and(|(prefix, _)| FORM_FACTORS.contains(&prefix));
        if track.contains(':') && !form_factor {
            return Err(no_such_track(&track));
        }
        let releases = merge_releases(&before, releases);
        let wire = track_wire(&track, &releases);
        state.content.tracks.insert(track.clone(), releases);
        Ok(wire)
    }))
}

async fn list_listings(
    State(play): State<Play>,
    Path((package, edit)): EditPath,
    headers: HeaderMap,
) -> Response {
    answer(
        play.on_edit(&headers, &package, &edit, Access::View, |_, state, _| {
            let mut out = Map::new();
            out.insert(
                "kind".into(),
                json!("androidpublisher#listingsListResponse"),
            );
            if !state.content.listings.is_empty() {
                let listings: Vec<Value> =
                    state.content.listings.values().map(Listing::wire).collect();
                out.insert("listings".into(), json!(listings));
            }
            Ok(Value::Object(out))
        }),
    )
}

/// Not documented: the wording for a language the listing does not have.
fn no_such_listing(language: &str) -> Response {
    refusal(
        404,
        "NOT_FOUND",
        "notFound",
        &format!("No listing found for language {language}."),
    )
}

async fn get_listing(
    State(play): State<Play>,
    Path((package, edit, language)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    answer(
        play.on_edit(
            &headers,
            &package,
            &edit,
            Access::View,
            |_, state, _| match state.content.listings.get(&language) {
                Some(listing) => Ok(listing.wire()),
                None => Err(no_such_listing(&language)),
            },
        ),
    )
}

/// Writes one language of the listing. `replace` is `edits.listings.update`
/// ("Creates or updates a localized store listing"): fields left out are
/// cleared. Otherwise it is `edits.listings.patch`: fields left out stay.
///
/// Not documented: whether a patch may create a language. The edits guide
/// says "You can create a new localized store listing by calling
/// Edits.listings: update. You can modify an existing store listing by
/// calling Edits.listings: patch", and names no refusal. The stand-in lets
/// a patch create one.
fn write_listing(
    play: &Play,
    headers: &HeaderMap,
    (package, edit, language): (String, String, String),
    body: &Bytes,
    replace: bool,
) -> Response {
    answer(play.on_edit(headers, &package, &edit, Access::Release, |_, state, _| {
        let body = object(body)?;
        known_fields(
            &body,
            "resource",
            &["language", "title", "fullDescription", "shortDescription", "video"],
        )?;
        if !is_language_tag(&language) {
            return Err(invalid(&format!("Invalid language code: \"{language}\".")));
        }
        let mut listing = match state.content.listings.get(&language) {
            Some(listing) if !replace => listing.clone(),
            _ => Listing::default(),
        };
        listing.language = language.clone();
        for (name, limit, slot) in [
            ("title", MAX_TITLE_CHARS, &mut listing.title),
            (
                "shortDescription",
                MAX_SHORT_DESCRIPTION_CHARS,
                &mut listing.short_description,
            ),
            (
                "fullDescription",
                MAX_FULL_DESCRIPTION_CHARS,
                &mut listing.full_description,
            ),
            ("video", usize::MAX, &mut listing.video),
        ] {
            let Some(text) = text_field(&body, name, "resource")? else {
                continue;
            };
            if text.chars().count() > limit {
                return Err(invalid(&format!(
                    "The {name} of the {language} listing is too long: the limit is {limit} characters."
                )));
            }
            *slot = Some(text);
        }
        let wire = listing.wire();
        state.content.listings.insert(language.clone(), listing);
        Ok(wire)
    }))
}

async fn put_listing(
    State(play): State<Play>,
    Path(path): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    write_listing(&play, &headers, path, &body, true)
}

async fn patch_listing(
    State(play): State<Play>,
    Path(path): Path<(String, String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    write_listing(&play, &headers, path, &body, false)
}

async fn delete_listing(
    State(play): State<Play>,
    Path((package, edit, language)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    let deleted = play.on_edit(
        &headers,
        &package,
        &edit,
        Access::Release,
        |_, state, _| match state.content.listings.remove(&language) {
            Some(_) => Ok(()),
            None => Err(no_such_listing(&language)),
        },
    );
    match deleted {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(refusal) => refusal,
    }
}

async fn delete_listings(
    State(play): State<Play>,
    Path((package, edit)): EditPath,
    headers: HeaderMap,
) -> Response {
    let deleted = play.on_edit(&headers, &package, &edit, Access::Release, |_, state, _| {
        state.content.listings.clear();
        Ok(())
    });
    match deleted {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(refusal) => refusal,
    }
}

type ImagePath = Path<(String, String, String, String)>;

/// The `AppImageType` values, with the most pictures each takes: up to 8
/// screenshots for each type of device
/// (<https://support.google.com/googleplay/android-developer/answer/9866151>)
/// and one of everything else.
const IMAGE_TYPES: [(&str, usize); 8] = [
    ("phoneScreenshots", 8),
    ("sevenInchScreenshots", 8),
    ("tenInchScreenshots", 8),
    ("tvScreenshots", 8),
    ("wearScreenshots", 8),
    ("icon", 1),
    ("featureGraphic", 1),
    ("tvBanner", 1),
];
/// `maxSize` of `edits.images.upload` in Google's discovery document.
const MAX_IMAGE_BYTES: usize = 15_728_640;

fn most_images(image_type: &str) -> Result<usize, Response> {
    IMAGE_TYPES
        .iter()
        .find(|(name, _)| *name == image_type)
        .map(|(_, most)| *most)
        .ok_or_else(|| {
            invalid(&format!(
                "Invalid value at 'image_type' (AppImageType), \"{image_type}\""
            ))
        })
}

/// `edits.images.list`: "There must be a store listing for the specified
/// language."
async fn list_images(
    State(play): State<Play>,
    Path((package, edit, language, image_type)): ImagePath,
    headers: HeaderMap,
) -> Response {
    answer(
        play.on_edit(&headers, &package, &edit, Access::View, |_, state, _| {
            most_images(&image_type)?;
            if !state.content.listings.contains_key(&language) {
                return Err(no_such_listing(&language));
            }
            Ok(images_wire(
                "images",
                state.content.images.get(&(language, image_type)),
            ))
        }),
    )
}

/// Google leaves an empty list out of its JSON.
fn images_wire(name: &str, images: Option<&Vec<Image>>) -> Value {
    match images {
        Some(images) if !images.is_empty() => {
            json!({ name: images.iter().map(Image::wire).collect::<Vec<_>>() })
        }
        _ => json!({}),
    }
}

/// `edits.images.deleteall`: "Providing a language that is not supported by
/// the App is a no-op", and so is a type with no images.
async fn delete_images(
    State(play): State<Play>,
    Path((package, edit, language, image_type)): ImagePath,
    headers: HeaderMap,
) -> Response {
    answer(
        play.on_edit(&headers, &package, &edit, Access::Release, |_, state, _| {
            most_images(&image_type)?;
            let gone = state.content.images.remove(&(language, image_type));
            Ok(images_wire("deleted", gone.as_ref()))
        }),
    )
}

/// `edits.images.upload`: "Uploads an image of the specified language and
/// image type, and adds to the edit."
///
/// "Providing a language that is not supported by the App is a no-op": the
/// stand-in then answers with an empty object, whose shape Google does not
/// document. Not documented either: the refusals of a file that is no
/// picture and of one picture too many.
async fn upload_image(
    State(play): State<Play>,
    Path((package, edit, language, image_type)): ImagePath,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    answer(
        play.on_edit(&headers, &package, &edit, Access::Release, |_, state, _| {
            let most = most_images(&image_type)?;
            check_upload(&query, &headers, "image/")?;
            if body.len() > MAX_IMAGE_BYTES {
                return Err(refusal(
                    413,
                    "INVALID_ARGUMENT",
                    "uploadTooLarge",
                    "The image is too large.",
                ));
            }
            if !(body.starts_with(b"\x89PNG\r\n\x1a\n") || body.starts_with(&[0xff, 0xd8, 0xff])) {
                return Err(invalid("The image is not a PNG or JPEG file."));
            }
            if !state.content.listings.contains_key(&language) {
                return Ok(json!({}));
            }
            state.content.images_made += 1;
            let image = Image {
                id: format!("stand-in-image-{}", state.content.images_made),
                sha1: hex(
                    ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, &body).as_ref(),
                ),
                sha256: hex(ring::digest::digest(&ring::digest::SHA256, &body).as_ref()),
            };
            let wire = image.wire();
            let images = state
                .content
                .images
                .entry((language, image_type.clone()))
                .or_default();
            if images.len() >= most {
                return Err(invalid(&format!(
                    "Too many images of type {image_type}: the limit is {most}."
                )));
            }
            images.push(image);
            Ok(json!({ "image": wire }))
        }),
    )
}
