//! A stand-in for the upload itself. NOT an Apple API.
//!
//! Oore uploads with `xcrun altool`, which talks to Apple endpoints no
//! document describes, so the stand-in does not imitate them. Instead a fake
//! `xcrun` script can post what it was asked to upload to
//! `POST /stand-in/altool/upload` (or `/validate`) and print the answer:
//! the body is what `altool --output-format json` would write to stdout, and
//! the `x-altool-exit-code` header is its exit status.
//!
//! The request is JSON: `bundle_id`, `version` (CFBundleShortVersionString),
//! `build_number` (CFBundleVersion), `key_id`, `issuer_id` and, optionally,
//! `file` (the name altool repeats in its success message).
//!
//! The rules are Apple's documented ones for version and build numbers
//! (Technical Note TN2420, "Version Numbers and Build Numbers",
//! <https://developer.apple.com/library/archive/technotes/tn2420/_index.html>)
//! and the refusals App Store Connect is known for. Not documented: the JSON
//! altool prints. Its keys here (`success-message`, `product-errors`,
//! `message`, `userInfo`, `NSLocalizedFailureReason`, `iris-code`) are the
//! ones seen in altool's output in public bug reports.

use std::cmp::Ordering;

use axum::extract::State as Shared;
use axum::http::HeaderValue;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::Role;
use super::state::State;
use super::store::{compare_dotted, dotted};
use super::{Core, testflight};

#[derive(Debug, Deserialize)]
pub struct Upload {
    pub bundle_id: String,
    pub version: String,
    pub build_number: String,
    pub key_id: String,
    pub issuer_id: String,
    #[serde(default)]
    pub file: Option<String>,
}

/// Why App Store Connect turns an upload down.
struct Refusal {
    reason: String,
    /// The API error code altool passes on, where there is one.
    iris_code: Option<&'static str>,
    status: u16,
}

fn refusal(status: u16, iris_code: Option<&'static str>, reason: impl Into<String>) -> Refusal {
    Refusal {
        reason: reason.into(),
        iris_code,
        status,
    }
}

/// Version states in which a version takes no more builds: App Review
/// approved it, or it is out.
///
/// Not documented: the exact moment a train closes. Apple's error says only
/// that it "is closed for new build submissions".
const CLOSED: [&str; 6] = [
    "ACCEPTED",
    "PENDING_DEVELOPER_RELEASE",
    "PENDING_APPLE_RELEASE",
    "PROCESSING_FOR_DISTRIBUTION",
    "READY_FOR_DISTRIBUTION",
    "REPLACED_WITH_NEW_VERSION",
];

/// The app an upload is for, or why Apple refuses it.
fn check(state: &State, upload: &Upload) -> Result<String, Refusal> {
    let role = state.keys.usable(&upload.key_id, &upload.issuer_id).ok_or_else(|| {
        refusal(
            401,
            Some("NOT_AUTHORIZED"),
            "Authentication credentials are missing or invalid. Provide a properly configured and signed bearer token, and make sure that it has not expired.",
        )
    })?;
    // "Developer: … upload builds". A key for reports alone can not.
    if role == Role::Sales {
        return Err(refusal(
            403,
            Some("FORBIDDEN_ERROR"),
            "The API key in use does not allow this request.",
        ));
    }
    let db = &state.db;
    let app = db
        .find("apps", |app| app.is("bundleId", &upload.bundle_id))
        .ok_or_else(|| {
            refusal(
                404,
                None,
                format!(
                    "No suitable application records were found. Verify your bundle identifier '{}' is correct and that you are signed in with an Apple ID that has access to the app in App Store Connect.",
                    upload.bundle_id
                ),
            )
        })?;
    if dotted(&upload.version).is_none() {
        return Err(refusal(
            409,
            Some("STATE_ERROR.VALIDATION_ERROR"),
            format!(
                "This bundle is invalid. The value for key CFBundleShortVersionString [{}] in the Info.plist file must be a period-separated list of at most three non-negative integers.",
                upload.version
            ),
        ));
    }
    if dotted(&upload.build_number).is_none() {
        return Err(refusal(
            409,
            Some("STATE_ERROR.VALIDATION_ERROR"),
            format!(
                "This bundle is invalid. The value for key CFBundleVersion [{}] in the Info.plist file must be a period-separated list of at most three non-negative integers.",
                upload.build_number
            ),
        ));
    }
    let versions: Vec<_> = db
        .all("appStoreVersions")
        .iter()
        .filter(|version| {
            version.one("app") == Some(app.id.as_str()) && version.is("platform", "IOS")
        })
        .collect();
    let closed = versions.iter().any(|version| {
        compare_dotted(&version.text("versionString"), &upload.version) == Ordering::Equal
            && CLOSED.contains(&version.text("appVersionState").as_str())
    });
    if closed {
        return Err(refusal(
            409,
            Some("STATE_ERROR.VALIDATION_ERROR"),
            format!(
                "Invalid Pre-Release Train. The train version '{}' is closed for new build submissions",
                upload.version
            ),
        ));
    }
    let approved = versions
        .iter()
        .filter(|version| CLOSED.contains(&version.text("appVersionState").as_str()))
        .map(|version| version.text("versionString"))
        .max_by(|a, b| compare_dotted(a, b));
    if let Some(approved) = approved
        && compare_dotted(&upload.version, &approved) == Ordering::Less
    {
        return Err(refusal(
            409,
            Some("STATE_ERROR.VALIDATION_ERROR"),
            format!(
                "This bundle is invalid. The value for key CFBundleShortVersionString [{}] in the Info.plist file must contain a higher version than that of the previously approved version [{approved}].",
                upload.version
            ),
        ));
    }
    // "For iOS apps, build numbers must be unique within each release
    // train", and Apple takes them only in rising order.
    let highest = db
        .all("builds")
        .iter()
        .filter(|build| {
            build.one("app") == Some(app.id.as_str())
                && build
                    .one("preReleaseVersion")
                    .and_then(|id| db.get("preReleaseVersions", id))
                    .is_some_and(|train| {
                        compare_dotted(&train.text("version"), &upload.version) == Ordering::Equal
                    })
        })
        .map(|build| build.text("version"))
        .max_by(|a, b| compare_dotted(a, b));
    if let Some(highest) = highest
        && compare_dotted(&upload.build_number, &highest) != Ordering::Greater
    {
        return Err(refusal(
            409,
            Some("ENTITY_ERROR.ATTRIBUTE.INVALID.DUPLICATE"),
            format!(
                "The bundle version must be higher than the previously uploaded version: \u{2018}{highest}\u{2019}."
            ),
        ));
    }
    Ok(app.id.clone())
}

fn printed(exit_code: u8, mut output: Value) -> Response {
    output["tool-version"] = json!("stand-in");
    output["tool-path"] = json!("/stand-in/altool");
    output["os-version"] = json!("stand-in");
    let mut response = axum::Json(output).into_response();
    response.headers_mut().insert(
        "x-altool-exit-code",
        HeaderValue::from(u16::from(exit_code)),
    );
    response
}

fn refused(refusal: &Refusal) -> Response {
    let mut info = json!({
        "NSLocalizedDescription": "Validation failed",
        "NSLocalizedFailureReason": refusal.reason,
        "status": refusal.status.to_string(),
    });
    if let Some(code) = refusal.iris_code {
        info["iris-code"] = json!(code);
    }
    printed(
        1,
        json!({ "product-errors": [{
            "code": refusal.status,
            "message": "Validation failed",
            "userInfo": info,
        }]}),
    )
}

async fn run(core: Core, upload: Upload, keep: bool) -> Response {
    let now = core.shared.clock.now();
    let mut state = core.state.lock().unwrap();
    let app = match check(&state, &upload) {
        Ok(app) => app,
        Err(refusal) => return refused(&refusal),
    };
    let file = upload.file.as_deref().unwrap_or("app.ipa");
    if !keep {
        return printed(
            0,
            json!({ "success-message": format!("No errors validating archive at '{file}'.") }),
        );
    }
    testflight::receive_build(
        &mut state.db,
        &app,
        &upload.version,
        &upload.build_number,
        now,
    );
    printed(
        0,
        json!({ "success-message": format!("No errors uploading '{file}'.") }),
    )
}

/// `POST /stand-in/altool/upload`: as `altool --upload-app`. The build is
/// listed at once and is `PROCESSING`.
pub async fn upload(
    Shared(core): Shared<Core>,
    axum::Json(upload): axum::Json<Upload>,
) -> Response {
    run(core, upload, true).await
}

/// `POST /stand-in/altool/validate`: as `altool --validate-app`. Nothing is
/// kept.
pub async fn validate(
    Shared(core): Shared<Core>,
    axum::Json(upload): axum::Json<Upload>,
) -> Response {
    run(core, upload, false).await
}
