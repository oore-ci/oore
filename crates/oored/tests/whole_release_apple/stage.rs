//! What most tests start from: Apple with one app, and an Oore whose app is
//! connected to it with a key Apple knows.

use oore_contract::service_urls::Service;
use oore_fakes::apple::{ApiKey, Apple, Role};
use serde_json::{Value, json};

use crate::api::{Api, App, Pipeline};
use crate::asc::AppStoreApi;
use crate::console::Console;
use crate::fixtures::Repo;
use crate::harness::{Oore, wait_for};
use crate::runner::{ActingRunner, Ipa, Job, altool};

pub const BUNDLE_ID: &str = "build.oore.wholerelease";
pub const KEY_ID: &str = "WHOLERELEASE1";
/// How many looks at a release pass between two requests to re-read the store.
const ASK_EVERY: u32 = 100;
pub const ISSUER_ID: &str = "69a6de70-03db-47e3-e053-5b8c7c11a4d1";

/// A `.oore.yaml` (version 2) with an iOS target that publishes as `publish`
/// says: the YAML of the target's `publish`.
pub fn ios_pipeline(publish: &str) -> String {
    format!(
        "version: 2\ntargets:\n  ios:\n    build: echo \"a Mac would build here\"\n    artifacts: ['build/ios/ipa/*.ipa']\n    publish: {publish}\n"
    )
}

/// Apple, Oore, and one app that both know.
pub struct Stage {
    pub apple: Apple,
    /// The app's id at Apple.
    pub apple_app: String,
    pub key: ApiKey,
    pub oore: Oore,
    pub owner: Api,
    pub app: App,
    pub pipeline: Pipeline,
    /// Oore's id of the stored App Store Connect key.
    pub stored_key: String,
    /// The app's repository.
    pub repo: Repo,
}

impl Stage {
    /// Apple has the app (never released) and an Admin key; Oore has the
    /// key, the app connected with it, and a pipeline whose file publishes
    /// as `publish` says.
    pub async fn start(publish: &str) -> Self {
        Self::start_with_role(publish, Role::Admin).await
    }

    pub async fn start_with_role(publish: &str, role: Role) -> Self {
        Self::start_with_files(&[(".oore.yaml", ios_pipeline(publish).as_bytes())], role).await
    }

    /// The same, with `files` as the repository: its `.oore.yaml` and what
    /// that names.
    pub async fn start_with_files(files: &[(&str, &[u8])], role: Role) -> Self {
        let apple = Apple::start().await;
        let apple_app = apple.add_app(BUNDLE_ID, "Whole Release");
        let key = apple.add_key(KEY_ID, ISSUER_ID, role);
        let oore =
            Oore::start_with(&[(Service::AppStoreConnect.env(), apple.served.url.clone())]).await;
        let owner = oore.sign_in_owner().await;
        let repo = Repo::create(oore.new_dir("repo"), files);
        let app = owner.create_app("Demo", &repo.path).await;
        let stored_key = owner.add_app_store_key("Team key", &key).await;
        owner.connect_app_store(&app, &stored_key, BUNDLE_ID).await;
        let pipeline = owner.create_pipeline(&app, "release", ".oore.yaml").await;
        Self {
            apple,
            apple_app,
            key,
            oore,
            owner,
            app,
            pipeline,
            stored_key,
            repo,
        }
    }

    /// Runs a build of the pipeline with the test as its runner: the IPA is
    /// stored, "altool" uploads it to Apple with the app's key, and the
    /// daemon is told. Returns the release Oore recorded for it.
    pub async fn upload(&self, runner: &ActingRunner, ipa: &Ipa, groups: Option<&[&str]>) -> Value {
        let (job, uploaded) = self.upload_attempt(runner, ipa).await;
        assert!(uploaded.succeeded(), "altool failed: {uploaded:?}");
        runner.report_upload(&job, ipa, groups).await;
        runner.finish(&job).await;
        let releases = self.owner.releases_of_build(&job.build_id).await;
        assert_eq!(releases.len(), 1, "one release for the build: {releases:?}");
        releases[0].clone()
    }

    /// The same up to and including "altool", whatever Apple answers. The
    /// build is left running.
    pub async fn upload_attempt(
        &self,
        runner: &ActingRunner,
        ipa: &Ipa,
    ) -> (Job, crate::runner::Altool) {
        self.owner.start_build(&self.app, &self.pipeline).await;
        let job = runner.claim().await;
        runner.store_ipa(&job, ipa).await;
        let uploaded = altool(
            &self.apple,
            "upload",
            ipa,
            &self.key.key_id,
            &self.key.issuer_id,
        )
        .await;
        (job, uploaded)
    }

    /// Waits until the release looks as `done` wants. Oore reads App Store
    /// Connect on a timer; while the release offers "retry" this asks for the
    /// next reading to be now.
    pub async fn follow(&self, release: &str, what: &str, done: impl Fn(&Value) -> bool) -> Value {
        let mut looks = 0u32;
        wait_for(&format!("release {release}: {what}"), || {
            looks += 1;
            let ask = looks % ASK_EVERY == 1;
            let done = &done;
            async move {
                let detail = self.owner.release(release).await;
                if done(&detail["release"]) {
                    return Some(detail);
                }
                let can_retry = detail["release"]["allowed_actions"]
                    .as_array()
                    .is_some_and(|actions| actions.iter().any(|action| action == "retry"));
                if ask && can_retry {
                    self.owner.try_release_action(release, "retry").await;
                }
                None
            }
        })
        .await
    }

    /// A Mac runner, played by the test.
    pub async fn runner(&self) -> ActingRunner {
        ActingRunner::register(&self.oore, &self.owner, "mac").await
    }

    /// Someone with the team's key at work in App Store Connect.
    pub fn console(&self) -> Console<'_> {
        Console::new(&self.apple, &self.key)
    }

    /// Has Oore look at the store now ("Sync stores") and returns the
    /// release it has for `version`.
    pub async fn adopt(&self, version: &str) -> Value {
        let answer = self.owner.sync_stores(&self.app).await;
        assert_eq!(answer["errors"], json!([]), "the sync went through");
        self.owner
            .releases(&self.app)
            .await
            .into_iter()
            .find(|release| release["version_name"] == version)
            .unwrap_or_else(|| panic!("Oore found no release for version {version}"))
    }

    /// The build Apple has for an IPA.
    pub fn build_at_apple(&self, ipa: &Ipa) -> String {
        self.apple
            .find_build(&self.apple_app, &ipa.version, &ipa.build_number)
            .expect("Apple has the build")
    }
}

/// A release's id.
pub fn id(release: &Value) -> &str {
    release["id"].as_str().expect("a release id")
}

/// Whether Oore offers `action` for a release.
pub fn offers(release: &Value, action: &str) -> bool {
    release["allowed_actions"]
        .as_array()
        .is_some_and(|actions| actions.iter().any(|offered| offered == action))
}
