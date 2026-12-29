//! The GitLab stand-in.

use axum::Router;

use crate::common::{Served, Shared, serve};

/// A running GitLab stand-in.
#[derive(Clone)]
pub struct GitLab {
    pub served: Served,
}

impl GitLab {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let router = Router::new();
        Self {
            served: serve(router, shared).await,
        }
    }
}
