//! Names in place of IDs for calls that go straight to the API.

use serde_json::{Map, Value};

use crate::args::Id;
use crate::{Cx, OpError, app, build, pipeline};

/// The ID of the app, pipeline or build that `value` names, when `field` is
/// one of theirs. Other values come back as they are.
pub async fn id_for(cx: &Cx<'_>, field: &str, value: &str) -> Result<String, OpError> {
    Ok(match field {
        "project_id" => app::resolve(cx.api, value).await?.id,
        "pipeline_id" => pipeline::resolve(cx.api, value, None).await?.id,
        "build_id" => build::find::resolve(cx, &Id::from(value)).await?,
        _ => value.to_string(),
    })
}

/// The same for each field of `fields`.
pub async fn ids_for(
    cx: &Cx<'_>,
    fields: &Map<String, Value>,
) -> Result<Map<String, Value>, OpError> {
    let mut out = fields.clone();
    for (field, value) in &mut out {
        if let Value::String(name) = value {
            *name = id_for(cx, field, name).await?;
        }
    }
    Ok(out)
}
