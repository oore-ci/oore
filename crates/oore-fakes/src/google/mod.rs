//! The Google stand-in: one server for every `*.googleapis.com` host Oore
//! calls. Their paths do not overlap:
//!
//! - `/token`: OAuth 2.0 for service accounts ([`oauth`])
//! - `/androidpublisher/v3/…`, `/upload/androidpublisher/v3/…`: Play publishing ([`play`])
//! - `/v1beta1/apps/…`: Play Developer Reporting ([`reporting`])
//! - `/v1beta1/projects/…`: Firebase Management ([`firebase`])
//! - `/v1alpha/projects/…`: Firebase Crashlytics ([`crashlytics`])

pub mod crashlytics;
pub mod firebase;
pub mod oauth;
pub mod play;
pub mod reporting;

use axum::Router;

use crate::common::{Served, Shared, serve};

/// A running Google stand-in.
#[derive(Clone)]
pub struct Google {
    pub served: Served,
    pub accounts: oauth::Accounts,
    pub play: play::Play,
    pub reporting: reporting::Reporting,
    pub firebase: firebase::Firebase,
    pub crashlytics: crashlytics::Crashlytics,
}

impl Google {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let accounts = oauth::Accounts::new(shared.clock.clone());
        let play = play::Play::new(&shared, &accounts);
        let reporting = reporting::Reporting::new(&shared, &accounts);
        let firebase = firebase::Firebase::new(&shared, &accounts);
        let crashlytics = crashlytics::Crashlytics::new(&shared, &accounts, &firebase);
        let router = Router::new()
            .merge(accounts.router())
            .merge(play.router())
            .merge(reporting.router())
            .merge(firebase.router())
            .merge(crashlytics.router());
        Self {
            served: serve(router, shared).await,
            accounts,
            play,
            reporting,
            firebase,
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
