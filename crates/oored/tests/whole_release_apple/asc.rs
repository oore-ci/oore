//! The App Store parts of Oore's public HTTP API, as the web app calls them.

use base64::Engine;
use oore_fakes::apple::ApiKey;
use reqwest::Method;
use serde_json::{Value, json};

use crate::api::{Api, App};

/// The App Store calls a test makes, on top of the shared [`Api`].
pub trait AppStoreApi {
    /// Stores an App Store Connect API key for every app, as Settings does.
    /// Returns Oore's id of the key.
    async fn add_app_store_key(&self, name: &str, key: &ApiKey) -> String;
    /// Connects the app to App Store Connect with a stored key.
    async fn connect_app_store(&self, app: &App, key: &str, bundle_id: &str) -> Value;
    /// "Test connection": what Oore says after asking Apple.
    async fn test_app_store(&self, app: &App, key: &str, bundle_id: &str) -> Value;
    /// "Check the stores now" for one app.
    async fn sync_stores(&self, app: &App) -> Value;
    /// The app's releases, newest first.
    async fn releases(&self, app: &App) -> Vec<Value>;
    /// One release with its history: `release` and `history`.
    async fn release(&self, id: &str) -> Value;
    /// A release control such as `pause` or `release_now`. Returns the status
    /// and the answer, for a test that expects a refusal.
    async fn try_release_action(&self, id: &str, action: &str) -> (reqwest::StatusCode, Value);
    /// A release control that must work. Returns the release.
    async fn release_action(&self, id: &str, action: &str) -> Value;
}

impl AppStoreApi for Api {
    async fn add_app_store_key(&self, name: &str, key: &ApiKey) -> String {
        let created = self
            .post(
                "/v1/app-store-connect-keys",
                json!({
                    "name": name,
                    "key_id": key.key_id,
                    "issuer_id": key.issuer_id,
                    "private_key_base64": base64::engine::general_purpose::STANDARD
                        .encode(key.private_key_pem),
                }),
            )
            .await;
        created["key"]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no key in the answer: {created}"))
            .to_string()
    }

    async fn connect_app_store(&self, app: &App, key: &str, bundle_id: &str) -> Value {
        self.put(
            &format!("/v1/projects/{}/stores/app-store", app.id),
            json!({ "app_store_connect_key_id": key, "bundle_id": bundle_id }),
        )
        .await
    }

    async fn test_app_store(&self, app: &App, key: &str, bundle_id: &str) -> Value {
        self.post(
            &format!("/v1/projects/{}/stores/app-store/test", app.id),
            json!({ "app_store_connect_key_id": key, "bundle_id": bundle_id }),
        )
        .await
    }

    async fn sync_stores(&self, app: &App) -> Value {
        self.post("/v1/releases/store-sync", json!({ "project_id": app.id }))
            .await
    }

    async fn releases(&self, app: &App) -> Vec<Value> {
        let listed = self
            .get(&format!("/v1/releases?project_id={}", app.id))
            .await;
        listed["releases"].as_array().cloned().unwrap_or_default()
    }

    async fn release(&self, id: &str) -> Value {
        self.get(&format!("/v1/releases/{id}")).await
    }

    async fn try_release_action(&self, id: &str, action: &str) -> (reqwest::StatusCode, Value) {
        self.send(
            Method::POST,
            &format!("/v1/releases/{id}/{action}"),
            Some(&json!({})),
        )
        .await
    }

    async fn release_action(&self, id: &str, action: &str) -> Value {
        self.post(&format!("/v1/releases/{id}/{action}"), json!({}))
            .await
    }
}
