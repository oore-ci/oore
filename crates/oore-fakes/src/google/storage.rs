//! The Cloud Storage bucket Google Play writes an account's monthly reports
//! to, read as objects of the JSON API:
//!
//! - <https://support.google.com/googleplay/android-developer/answer/6135870>
//! - <https://cloud.google.com/storage/docs/json_api/v1/objects/get>
//!
//! Served: `objects.get` with `alt=media`. A test writes a report as text and
//! the stand-in serves it in UTF-16 with a byte order mark, as Google does.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use super::oauth::{Accounts, CLOUD_PLATFORM_SCOPE};
use super::play::refusal;

const READ_SCOPES: [&str; 4] = [
    "https://www.googleapis.com/auth/devstorage.read_only",
    "https://www.googleapis.com/auth/devstorage.read_write",
    "https://www.googleapis.com/auth/devstorage.full_control",
    CLOUD_PLATFORM_SCOPE,
];

#[derive(Default)]
struct Bucket {
    readers: HashSet<String>,
    objects: HashMap<String, Vec<u8>>,
}

/// The report buckets of Play Console developer accounts.
#[derive(Clone)]
pub struct Storage {
    accounts: Accounts,
    buckets: Arc<Mutex<HashMap<String, Bucket>>>,
}

impl Storage {
    pub fn new(accounts: &Accounts) -> Self {
        Self {
            accounts: accounts.clone(),
            buckets: Arc::default(),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/storage/v1/b/{bucket}/o/{object}", get(read))
            .with_state(self.clone())
    }

    fn bucket<T>(&self, name: &str, change: impl FnOnce(&mut Bucket) -> T) -> T {
        change(
            self.buckets
                .lock()
                .unwrap()
                .entry(name.to_string())
                .or_default(),
        )
    }

    /// Lets a service account read the bucket: "View app information and
    /// download bulk reports" for the whole developer account.
    pub fn grant(&self, email: &str, bucket: &str) {
        self.bucket(bucket, |bucket| bucket.readers.insert(email.to_string()));
    }

    pub fn revoke(&self, email: &str, bucket: &str) {
        self.bucket(bucket, |bucket| bucket.readers.remove(email));
    }

    /// Writes the installs report of one month (`202612`) by app version.
    pub fn put_installs(&self, bucket: &str, package: &str, month: &str, csv: &str) {
        let bytes = [0xFF, 0xFE]
            .into_iter()
            .chain(csv.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        let name = format!("stats/installs/installs_{package}_{month}_app_version.csv");
        self.bucket(bucket, |bucket| bucket.objects.insert(name, bytes));
    }
}

async fn read(
    State(storage): State<Storage>,
    Path((name, object)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let caller = match storage.accounts.authorize(&headers, &READ_SCOPES) {
        Ok(caller) => caller,
        Err(refused) => return refused,
    };
    let buckets = storage.buckets.lock().unwrap();
    let Some(bucket) = buckets.get(&name) else {
        return refusal(
            404,
            "NOT_FOUND",
            "notFound",
            "The specified bucket does not exist.",
        );
    };
    if !bucket.readers.contains(&caller.email) {
        return refusal(
            403,
            "PERMISSION_DENIED",
            "forbidden",
            &format!(
                "{} does not have storage.objects.get access to the Google Cloud Storage object. Permission 'storage.objects.get' denied on resource (or it may not exist).",
                caller.email
            ),
        );
    }
    let Some(bytes) = bucket.objects.get(&object) else {
        return refusal(
            404,
            "NOT_FOUND",
            "notFound",
            &format!("No such object: {name}/{object}"),
        );
    };
    if query.get("alt").map(String::as_str) != Some("media") {
        return refusal(
            501,
            "UNIMPLEMENTED",
            "notImplemented",
            "The stand-in serves alt=media only.",
        );
    }
    (
        [("content-type", "text/csv; charset=utf-16le")],
        bytes.clone(),
    )
        .into_response()
}
