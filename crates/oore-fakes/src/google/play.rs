//! TODO(play): the stand-in.

use axum::Router;

use super::oauth::Accounts;
use crate::common::Shared;

#[derive(Clone)]
pub struct Play {
    #[allow(dead_code)]
    shared: Shared,
    #[allow(dead_code)]
    accounts: Accounts,
}

impl Play {
    pub fn new(shared: &Shared, accounts: &Accounts) -> Self {
        Self {
            shared: shared.clone(),
            accounts: accounts.clone(),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
    }
}
