//! The GitHub stand-in.

use axum::Router;

use crate::common::{Served, Shared, serve};

/// A running GitHub stand-in.
#[derive(Clone)]
pub struct GitHub {
    pub served: Served,
}

impl GitHub {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let router = Router::new();
        Self {
            served: serve(router, shared).await,
        }
    }
}
