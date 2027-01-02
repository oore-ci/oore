//! Stand-ins for the services Oore releases through: Google (Play, Play
//! vitals, Firebase, Crashlytics), App Store Connect, GitHub and GitLab.
//!
//! Each one is a small server on a loopback port that keeps state and answers
//! as the real service's public documents say it does: the same paths, the
//! same shapes, the same refusals. Tests point Oore at them (see
//! `oore_contract::service_urls`) and run a whole release, then plant faults
//! (a refusal, a slow answer, an answer lost on the way, an expired key) and
//! run it again.
//!
//! A stand-in is written from the service's documents, never from what Oore's
//! own code expects. Where it copies Oore's reading of an answer it can only
//! agree with Oore, and the point is to catch Oore being wrong. Each handler
//! names the document it follows. They will still differ from the real
//! services where the documents are silent or wrong.

// A handler's refusal is a whole answer, so its error type is a `Response`.
#![allow(clippy::result_large_err)]

pub mod common;
mod helpers;
pub mod keys;

#[cfg(feature = "apple")]
pub mod apple;
#[cfg(feature = "github")]
pub mod github;
#[cfg(feature = "gitlab")]
pub mod gitlab;
#[cfg(feature = "google")]
pub mod google;

pub use common::{Asked, Clock, Fault, Faults, Requests, Served, Shared};
pub use helpers::{mock_play, write_script};

/// Every stand-in, started together.
#[cfg(all(
    feature = "apple",
    feature = "firebase",
    feature = "github",
    feature = "gitlab",
    feature = "play"
))]
pub struct World {
    pub apple: apple::Apple,
    pub github: github::GitHub,
    pub gitlab: gitlab::GitLab,
    pub google: google::Google,
}

#[cfg(all(
    feature = "apple",
    feature = "firebase",
    feature = "github",
    feature = "gitlab",
    feature = "play"
))]
impl World {
    pub async fn start() -> Self {
        Self {
            apple: apple::Apple::start().await,
            github: github::GitHub::start().await,
            gitlab: gitlab::GitLab::start().await,
            google: google::Google::start().await,
        }
    }

    /// The variables that point a spawned `oored` or `oore` at this world.
    /// GitLab has none: Oore reaches it at the address of the integration.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        use oore_contract::service_urls::Service;
        vec![
            (Service::GoogleApis.env(), self.google.served.url.clone()),
            (
                Service::AppStoreConnect.env(),
                self.apple.served.url.clone(),
            ),
            (Service::GitHubApi.env(), self.github.served.url.clone()),
        ]
    }

    /// Points this process's own Oore code at this world. Returns `false` if
    /// the process already used another address.
    pub fn use_in_this_process(&self) -> bool {
        use oore_contract::service_urls::{Service, use_stand_in};
        use_stand_in(Service::GoogleApis, &self.google.served.url)
            & use_stand_in(Service::AppStoreConnect, &self.apple.served.url)
            & use_stand_in(Service::GitHubApi, &self.github.served.url)
    }
}
