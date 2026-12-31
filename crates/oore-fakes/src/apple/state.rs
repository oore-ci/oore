//! Everything one Apple stand-in knows, behind one lock.

use std::collections::HashMap;

use serde_json::Value;

use super::auth::Keys;
use super::store::Db;

/// Behaviour Apple's documents leave open, for a test to choose.
#[derive(Debug, Clone)]
pub struct Knobs {
    /// What `GET /v1/appStoreVersions/{id}/build` and its like answer when
    /// there is nothing on the other side. Apple's schema makes `data` a
    /// required object and lists 404 for these paths, yet clients such as
    /// fastlane are written for `"data": null` with 200. `false`, the
    /// default, answers 200 with `null`.
    pub missing_to_one_is_404: bool,
    /// Whether `canceled: true` is taken for a review submission that was
    /// never submitted (`READY_FOR_REVIEW`).
    pub drafts_can_be_canceled: bool,
    /// How many distribution certificates of one type the team may hold.
    pub certificate_limit: usize,
    /// The `certificateContent` of the next certificates Apple issues: the
    /// stand-in cannot sign a certificate for a CSR itself.
    pub issued_certificate_content: Option<String>,
    /// How many resources a list holds when the request has no `limit`.
    pub default_limit: usize,
}

impl Default for Knobs {
    fn default() -> Self {
        Self {
            missing_to_one_is_404: false,
            drafts_can_be_canceled: true,
            certificate_limit: 3,
            issued_certificate_content: None,
            default_limit: 50,
        }
    }
}

/// A reason App Review's checks refuse a version, planted by a test.
#[derive(Debug, Clone)]
pub struct Block {
    /// The resource it is about, such as `/v1/appScreenshotSets/9`.
    pub path: String,
    pub code: String,
    pub detail: String,
}

#[derive(Default)]
pub struct State {
    pub db: Db,
    pub keys: Keys,
    pub knobs: Knobs,
    /// Planted reasons, by app id.
    pub blocks: HashMap<String, Vec<Block>>,
    /// TestFlight counts, by build id.
    pub usage: HashMap<String, Value>,
    /// Power and performance metrics, by app or build id.
    pub perf: HashMap<String, Value>,
}
