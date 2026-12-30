//! A person at work in App Store Connect, outside Oore: the test's own calls
//! to the App Store Connect API, as Apple documents it, to put Apple in a
//! state Oore then has to deal with (a version someone submitted by hand, a
//! version in a phased release).

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use oore_fakes::apple::{ApiKey, Apple, Processed};
use reqwest::Method;
use serde_json::{Value, json};

/// How a version made in the console is released once approved.
#[derive(Debug, Clone, Copy)]
pub enum ReleaseType {
    AfterApproval,
    Manual,
    /// At the start of the hour this many hours from now.
    Scheduled {
        hours_ahead: i64,
    },
}

/// App Store Connect's API with a key of the team.
pub struct Console<'a> {
    apple: &'a Apple,
    key: &'a ApiKey,
    http: reqwest::Client,
}

impl<'a> Console<'a> {
    pub fn new(apple: &'a Apple, key: &'a ApiKey) -> Self {
        Self {
            apple,
            key,
            http: reqwest::Client::builder()
                .no_proxy()
                .build()
                .expect("build a client"),
        }
    }

    /// A token as
    /// <https://developer.apple.com/documentation/appstoreconnectapi/generating-tokens-for-api-requests>
    /// describes it, by Apple's clock.
    fn token(&self) -> String {
        let now = self.apple.served.shared.clock.now();
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some(self.key.key_id.clone());
        let claims = json!({
            "iss": self.key.issuer_id,
            "iat": now,
            "exp": now + 600,
            "aud": "appstoreconnect-v1",
        });
        let key = EncodingKey::from_ec_pem(self.key.private_key_pem.as_bytes())
            .expect("the stand-in's key");
        jsonwebtoken::encode(&header, &claims, &key).expect("sign a token")
    }

    /// One call that must work. Returns the answer's `data`.
    async fn call(&self, method: Method, path: &str, body: Value) -> Value {
        let mut request = self
            .http
            .request(method.clone(), format!("{}{path}", self.apple.served.url))
            .bearer_auth(self.token());
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.expect("reach the stand-in");
        let status = response.status();
        let answer: Value = response.json().await.unwrap_or(Value::Null);
        assert!(
            status.is_success(),
            "{method} {path} was refused with {status}: {answer}"
        );
        answer["data"].clone()
    }

    /// A processed build with its export compliance answered, as after an
    /// upload from Xcode. Returns the build's id.
    pub async fn processed_build(&self, app: &str, version: &str, build_number: &str) -> String {
        let build = self.apple.receive_build(app, version, build_number);
        self.apple.finish_processing(&build, Processed::Valid);
        self.call(
            Method::PATCH,
            &format!("/v1/builds/{build}"),
            json!({ "data": {
                "type": "builds",
                "id": build,
                "attributes": { "usesNonExemptEncryption": false },
            }}),
        )
        .await;
        build
    }

    /// Creates the app's next version with a processed build attached and
    /// its listing filled in, ready to submit. Returns the version's id.
    pub async fn prepare_version(
        &self,
        app: &str,
        version: &str,
        build_number: &str,
        release: ReleaseType,
        phased: bool,
    ) -> String {
        let build = self.processed_build(app, version, build_number).await;
        let mut attributes = json!({ "platform": "IOS", "versionString": version });
        match release {
            ReleaseType::AfterApproval => attributes["releaseType"] = json!("AFTER_APPROVAL"),
            ReleaseType::Manual => attributes["releaseType"] = json!("MANUAL"),
            ReleaseType::Scheduled { hours_ahead } => {
                let now = self.apple.served.shared.clock.now();
                let at = (now / 3600 + hours_ahead) * 3600;
                let at = chrono::DateTime::from_timestamp(at, 0).expect("a date");
                attributes["releaseType"] = json!("SCHEDULED");
                attributes["earliestReleaseDate"] = json!(at.to_rfc3339());
            }
        }
        let created = self
            .call(
                Method::POST,
                "/v1/appStoreVersions",
                json!({ "data": {
                    "type": "appStoreVersions",
                    "attributes": attributes,
                    "relationships": {
                        "app": { "data": { "type": "apps", "id": app } },
                        "build": { "data": { "type": "builds", "id": build } },
                    },
                }}),
            )
            .await;
        let id = created["id"].as_str().expect("a version id").to_string();
        self.apple.fill_listing(&id);
        if phased {
            self.call(
                Method::POST,
                "/v1/appStoreVersionPhasedReleases",
                json!({ "data": {
                    "type": "appStoreVersionPhasedReleases",
                    "attributes": { "phasedReleaseState": "INACTIVE" },
                    "relationships": {
                        "appStoreVersion": { "data": { "type": "appStoreVersions", "id": id } },
                    },
                }}),
            )
            .await;
        }
        id
    }

    /// Submits a prepared version for App Review. Returns the review
    /// submission's id.
    pub async fn submit(&self, app: &str, version_id: &str) -> String {
        let submission = self
            .call(
                Method::POST,
                "/v1/reviewSubmissions",
                json!({ "data": {
                    "type": "reviewSubmissions",
                    "attributes": { "platform": "IOS" },
                    "relationships": { "app": { "data": { "type": "apps", "id": app } } },
                }}),
            )
            .await;
        let id = submission["id"].as_str().expect("a submission id");
        self.call(
            Method::POST,
            "/v1/reviewSubmissionItems",
            json!({ "data": {
                "type": "reviewSubmissionItems",
                "relationships": {
                    "reviewSubmission": { "data": { "type": "reviewSubmissions", "id": id } },
                    "appStoreVersion": { "data": { "type": "appStoreVersions", "id": version_id } },
                },
            }}),
        )
        .await;
        self.call(
            Method::PATCH,
            &format!("/v1/reviewSubmissions/{id}"),
            json!({ "data": {
                "type": "reviewSubmissions",
                "id": id,
                "attributes": { "submitted": true },
            }}),
        )
        .await;
        id.to_string()
    }
}
