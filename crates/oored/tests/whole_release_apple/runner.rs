//! The test as a Mac runner, for the one thing a real runner cannot do here.
//!
//! A real runner uploads to App Store Connect only an IPA it signed itself,
//! and it signs only on a Mac with Xcode. So for an App Store build the test
//! speaks the runner's protocol to the daemon: it registers a runner, claims
//! the build, stores an IPA with the facts a signing runner attaches to it,
//! plays `altool` against the stand-in, and reports the upload. The daemon
//! cannot tell the difference, and the daemon is what is under test.
//!
//! Every request here is one the real runner makes
//! (`crates/oored/src/runners.rs`, `artifacts.rs`, `pipeline_publish.rs`).

use std::time::Duration;

use oore_fakes::apple::Apple;
use reqwest::{Method, StatusCode};
use serde_json::{Value, json};

use crate::api::Api;
use crate::harness::{Oore, wait_for};

/// The runner protocol the daemon speaks (`RUNNER_PROTOCOL_VERSION`).
const PROTOCOL: u32 = oore_contract::RUNNER_PROTOCOL_VERSION;

/// A runner the test plays. It tells the daemon it is a Mac.
pub struct ActingRunner {
    http: reqwest::Client,
    base: String,
    pub id: String,
    token: String,
}

/// A build the acting runner claimed.
pub struct Job {
    pub build_id: String,
    /// The grant the daemon wants for anything secret about the build.
    signing_token: String,
}

/// What a signed IPA says about itself.
#[derive(Debug, Clone)]
pub struct Ipa {
    pub bundle_id: String,
    /// CFBundleShortVersionString.
    pub version: String,
    /// CFBundleVersion.
    pub build_number: String,
    /// The en-US release notes the runner read from the repository.
    pub notes: Option<String>,
}

impl Ipa {
    pub fn new(bundle_id: &str, version: &str, build_number: &str) -> Self {
        Self {
            bundle_id: bundle_id.to_string(),
            version: version.to_string(),
            build_number: build_number.to_string(),
            notes: None,
        }
    }

    /// The same IPA, built from a repository with en-US release notes.
    pub fn with_notes(mut self, notes: &str) -> Self {
        self.notes = Some(notes.to_string());
        self
    }

    /// The bytes stored as the build's artifact. Nothing reads them.
    fn bytes(&self) -> Vec<u8> {
        format!(
            "not an IPA: {} {} ({})",
            self.bundle_id, self.version, self.build_number
        )
        .into_bytes()
    }

    /// What the runner attaches to an IPA it signed for the App Store
    /// (`crates/oore-runner/src/ios_signing.rs`), which the daemon reads the
    /// app's identity from.
    fn metadata(&self) -> Value {
        json!({
            "ios_signing": { "effective_export_method": "app-store-connect" },
            "ios_app": {
                "bundle_identifier": self.bundle_id,
                "version": self.version,
                "build_number": self.build_number,
            },
        })
    }
}

impl ActingRunner {
    /// Registers a runner the way `oore runner register` does and says it is
    /// online.
    pub async fn register(oore: &Oore, owner: &Api, name: &str) -> Self {
        let registered = owner
            .post(
                "/v1/runners/register",
                json!({
                    "name": name,
                    "capabilities": { "os": "macos", "os_version": "15.5", "arch": "arm64" },
                }),
            )
            .await;
        let runner = Self {
            http: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(60))
                .build()
                .expect("build the runner's client"),
            base: oore.url.clone(),
            id: registered["runner"]["id"]
                .as_str()
                .expect("the daemon names the runner")
                .to_string(),
            token: registered["token"]
                .as_str()
                .expect("the daemon gives the runner a token")
                .to_string(),
        };
        runner
            .call(
                Method::POST,
                "/heartbeat",
                None,
                Some(json!({ "status": "online" })),
            )
            .await;
        runner
    }

    /// One request as the runner. `path` is below `/v1/runners/{id}`.
    async fn send(
        &self,
        method: Method,
        path: &str,
        job: Option<&Job>,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let url = format!("{}/v1/runners/{}{path}", self.base, self.id);
        let mut request = self
            .http
            .request(method.clone(), &url)
            .bearer_auth(&self.token);
        if let Some(job) = job {
            request = request.header("x-oore-signing-token", &job.signing_token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .unwrap_or_else(|error| panic!("{method} {path} did not reach the daemon: {error}"));
        let status = response.status();
        let bytes = response.bytes().await.unwrap_or_default();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn call(
        &self,
        method: Method,
        path: &str,
        job: Option<&Job>,
        body: Option<Value>,
    ) -> Value {
        let (status, answer) = self.send(method.clone(), path, job, body).await;
        assert!(
            status.is_success(),
            "{method} {path} was refused with {status}: {answer}"
        );
        answer
    }

    /// Claims the next queued build and says it is running.
    pub async fn claim(&self) -> Job {
        let job = wait_for("a build for the acting runner", || async {
            let answer = self
                .call(
                    Method::POST,
                    "/claim",
                    None,
                    Some(json!({ "protocol_version": PROTOCOL })),
                )
                .await;
            let job = answer.get("job").filter(|job| !job.is_null())?;
            Some(Job {
                build_id: job["build_id"].as_str()?.to_string(),
                signing_token: job["signing_token"].as_str()?.to_string(),
            })
        })
        .await;
        self.report_status(&job, "running", &[]).await;
        job
    }

    async fn report_status(&self, job: &Job, status: &str, steps: &[(&str, &str)]) {
        let steps: Vec<Value> = steps
            .iter()
            .map(|(name, status)| {
                json!({
                    "name": name, "status": status, "exit_code": 0,
                    "started_at": 0, "finished_at": 0, "duration_ms": 0,
                })
            })
            .collect();
        self.call(
            Method::POST,
            &format!("/jobs/{}/status", job.build_id),
            None,
            Some(json!({ "status": status, "steps": steps })),
        )
        .await;
    }

    /// The build's publish plan: what the daemon tells the runner to upload
    /// where, with the key to upload with.
    pub async fn publish_plan(&self, job: &Job) -> Value {
        self.call(
            Method::GET,
            &format!("/jobs/{}/publish", job.build_id),
            Some(job),
            None,
        )
        .await
    }

    /// What App Store Connect already has for the IPA's app and version,
    /// which the runner asks before it uploads.
    pub async fn preflight(&self, job: &Job, ipa: &Ipa) -> Value {
        self.call(
            Method::POST,
            &format!("/jobs/{}/app-store-preflight", job.build_id),
            Some(job),
            Some(json!({ "bundle_id": ipa.bundle_id, "version": ipa.version })),
        )
        .await
    }

    /// Stores the IPA as the build's artifact, as the runner does after
    /// signing it.
    pub async fn store_ipa(&self, job: &Job, ipa: &Ipa) {
        let bytes = ipa.bytes();
        let created = self
            .call(
                Method::POST,
                &format!("/jobs/{}/artifacts", job.build_id),
                None,
                Some(json!({
                    "name": "Runner.ipa",
                    "artifact_type": "ipa",
                    "file_size": bytes.len(),
                    "metadata": ipa.metadata(),
                })),
            )
            .await;
        let upload_url = created["upload_url"].as_str().expect("an upload link");
        // Local storage names its own address; like the real runner, send
        // the file to the daemon the runner talks to.
        const LOCAL_UPLOAD: &str = "/v1/artifacts/local-upload/";
        let upload_url = match upload_url.split_once(LOCAL_UPLOAD) {
            Some((_, token)) => format!("{}{LOCAL_UPLOAD}{token}", self.base),
            None => upload_url.to_string(),
        };
        let stored = self
            .http
            .put(&upload_url)
            .body(bytes)
            .send()
            .await
            .expect("send the IPA to the daemon");
        assert!(
            stored.status().is_success(),
            "the daemon refused the IPA with {}",
            stored.status()
        );
        let artifact = created["artifact"]["id"].as_str().expect("an artifact id");
        self.call(
            Method::POST,
            &format!("/jobs/{}/artifacts/{artifact}/complete", job.build_id),
            None,
            Some(json!({})),
        )
        .await;
    }

    /// Tells the daemon the IPA reached App Store Connect, as the runner does
    /// once `altool` succeeds. `groups` are the TestFlight groups it was
    /// uploaded for; none means the App Store.
    pub async fn try_report_upload(
        &self,
        job: &Job,
        ipa: &Ipa,
        groups: Option<&[&str]>,
    ) -> (StatusCode, Value) {
        let track = match groups {
            Some(groups) => groups.join(", "),
            None => "app_store".to_string(),
        };
        let mut result = json!({
            "store": "app_store",
            "track": track,
            "package_name": ipa.bundle_id,
            "version_code": ipa.build_number.split('.').next()
                .and_then(|number| number.parse::<i64>().ok()).unwrap_or(0),
            "version_name": ipa.version,
            "status": "uploaded",
        });
        if let Some(groups) = groups {
            result["testflight_groups"] = json!(groups);
        }
        if let Some(notes) = &ipa.notes {
            result["release_notes"] = json!([{ "locale": "en-US", "whats_new": notes }]);
        }
        self.send(
            Method::POST,
            &format!("/jobs/{}/publish-results", job.build_id),
            Some(job),
            Some(result),
        )
        .await
    }

    pub async fn report_upload(&self, job: &Job, ipa: &Ipa, groups: Option<&[&str]>) {
        let (status, answer) = self.try_report_upload(job, ipa, groups).await;
        assert!(
            status.is_success(),
            "the daemon refused the upload report with {status}: {answer}"
        );
    }

    /// Ends the build as succeeded, with the steps a real upload has.
    pub async fn finish(&self, job: &Job) {
        self.report_status(
            job,
            "succeeded",
            &[
                ("checkout", "succeeded"),
                ("Build iOS", "succeeded"),
                ("artifacts", "succeeded"),
                ("publish-app-store", "succeeded"),
            ],
        )
        .await;
    }

    /// Ends the build as failed at the upload.
    pub async fn fail(&self, job: &Job, why: &str) {
        self.call(
            Method::POST,
            &format!("/jobs/{}/status", job.build_id),
            None,
            Some(json!({ "status": "failed", "error_message": why })),
        )
        .await;
    }
}

/// What `altool` printed and how it ended.
#[derive(Debug)]
pub struct Altool {
    pub exit_code: i32,
    pub output: Value,
}

impl Altool {
    pub fn succeeded(&self) -> bool {
        self.exit_code == 0 && self.output.get("product-errors").is_none()
    }

    /// Apple's reason for a refusal.
    pub fn reason(&self) -> String {
        self.output["product-errors"][0]["userInfo"]["NSLocalizedFailureReason"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

/// Plays `xcrun altool --upload-app` (or `--validate-app`) with the key of a
/// publish plan: posts what altool would upload to the stand-in's own
/// upload route.
pub async fn altool(
    apple: &Apple,
    action: &str,
    ipa: &Ipa,
    key_id: &str,
    issuer_id: &str,
) -> Altool {
    let response = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("build a client")
        .post(format!("{}/stand-in/altool/{action}", apple.served.url))
        .json(&json!({
            "bundle_id": ipa.bundle_id,
            "version": ipa.version,
            "build_number": ipa.build_number,
            "key_id": key_id,
            "issuer_id": issuer_id,
            "file": "Runner.ipa",
        }))
        .send()
        .await
        .expect("reach the stand-in");
    let exit_code = response
        .headers()
        .get("x-altool-exit-code")
        .and_then(|value| value.to_str().ok()?.parse().ok())
        .expect("the stand-in says how altool ended");
    Altool {
        exit_code,
        output: response.json().await.expect("altool's JSON"),
    }
}
