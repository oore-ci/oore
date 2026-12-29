//! TODO(crashlytics): the stand-in.

use axum::Router;

use super::firebase::Firebase;
use super::oauth::Accounts;
use crate::common::Shared;

#[derive(Clone)]
pub struct Crashlytics {
    #[allow(dead_code)]
    shared: Shared,
    #[allow(dead_code)]
    accounts: Accounts,
    #[allow(dead_code)]
    firebase: Firebase,
}

impl Crashlytics {
    pub fn new(shared: &Shared, accounts: &Accounts, firebase: &Firebase) -> Self {
        Self {
            shared: shared.clone(),
            accounts: accounts.clone(),
            firebase: firebase.clone(),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
    }
}
