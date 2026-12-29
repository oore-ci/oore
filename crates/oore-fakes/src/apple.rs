//! The Apple stand-in.

use axum::Router;

use crate::common::{Served, Shared, serve};

/// A running Apple stand-in.
#[derive(Clone)]
pub struct Apple {
    pub served: Served,
}

impl Apple {
    pub async fn start() -> Self {
        let shared = Shared::default();
        let router = Router::new();
        Self {
            served: serve(router, shared).await,
        }
    }
}
