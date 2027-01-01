//! The Google stand-in: one server for every `*.googleapis.com` host Oore
//! calls. Their paths do not overlap:
//!
//! - `/token`: OAuth 2.0 for service accounts ([`oauth`])
//! - `/androidpublisher/v3/…`, `/upload/androidpublisher/v3/…`: Play publishing ([`play`])
//! - `/v1beta1/apps/…`: Play Developer Reporting ([`reporting`])
//! - `/storage/v1/b/…`: the bucket with Play's monthly reports ([`storage`])
//! - `/v1beta1/projects/…`: Firebase Management ([`firebase`])
//! - `/v1alpha/projects/…`: Firebase Crashlytics ([`crashlytics`])

#[cfg(feature = "firebase")]
pub mod crashlytics;
#[cfg(feature = "firebase")]
pub mod firebase;
pub mod oauth;
#[cfg(feature = "play")]
pub mod play;
#[cfg(feature = "play")]
pub mod reporting;
#[cfg(feature = "play")]
pub mod storage;

use axum::Router;

use crate::common::{Served, Shared, serve};

/// A running Google stand-in.
#[derive(Clone)]
pub struct Google {
    pub served: Served,
    pub accounts: oauth::Accounts,
    #[cfg(feature = "play")]
    pub play: play::Play,
    #[cfg(feature = "play")]
    pub reporting: reporting::Reporting,
    #[cfg(feature = "play")]
    pub storage: storage::Storage,
    #[cfg(feature = "firebase")]
    pub firebase: firebase::Firebase,
    #[cfg(feature = "firebase")]
    pub crashlytics: crashlytics::Crashlytics,
}

impl Google {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let accounts = oauth::Accounts::new(shared.clock.clone());
        let router = Router::new().merge(accounts.router());
        #[cfg(feature = "play")]
        let play = play::Play::new(&shared, &accounts);
        #[cfg(feature = "play")]
        let reporting = reporting::Reporting::new(&shared, &accounts);
        #[cfg(feature = "play")]
        let storage = storage::Storage::new(&accounts);
        #[cfg(feature = "play")]
        let router = router
            .merge(play.router())
            .merge(reporting.router())
            .merge(storage.router());
        #[cfg(feature = "firebase")]
        let firebase = firebase::Firebase::new(&shared, &accounts);
        #[cfg(feature = "firebase")]
        let crashlytics = crashlytics::Crashlytics::new(&shared, &accounts, &firebase);
        #[cfg(feature = "firebase")]
        let router = router.merge(firebase.router()).merge(crashlytics.router());
        Self {
            served: serve(router, shared).await,
            accounts,
            #[cfg(feature = "play")]
            play,
            #[cfg(feature = "play")]
            reporting,
            #[cfg(feature = "play")]
            storage,
            #[cfg(feature = "firebase")]
            firebase,
            #[cfg(feature = "firebase")]
            crashlytics,
        }
    }

    /// A new service account, as the JSON key file Google lets you download.
    /// Its `token_uri` is this stand-in's.
    pub fn service_account(&self, email: &str) -> String {
        self.accounts
            .create(email, &format!("{}/token", self.served.url))
    }
}
