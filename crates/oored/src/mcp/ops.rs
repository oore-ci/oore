//! The operations of `oore-ops` as MCP tools.

use std::sync::Arc;
use std::time::Duration;

use oore_ops::{Api, BoxFuture, Cx, Effect, Entry, Method, OpError, Request};
use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

use super::answer::{ToolError, allow_waiting};
use super::arguments;
use super::client::{ApiClient, ApiFailure};

/// The longest one tool call takes. Clients give up on a call after a
/// minute.
const LONGEST_WAIT: Duration = Duration::from_secs(45);
const POLL: Duration = Duration::from_secs(3);

/// The MCP description of an operation.
pub fn describe(entry: &Entry) -> Tool {
    let meta = &entry.meta;
    let mut annotations = ToolAnnotations::new().open_world(false);
    // The other two mean something only for a tool that changes things.
    annotations = match meta.effect {
        Effect::Read => annotations.read_only(true),
        _ => annotations
            .read_only(false)
            .destructive(meta.destructive)
            .idempotent(meta.idempotent),
    };
    let description = format!("{} {}", meta.about, meta.for_agents);
    let mut output = (entry.output_schema)();
    if meta.effect != Effect::Read {
        allow_waiting(&mut output);
    }
    Tool::new(
        meta.tool,
        description.trim_end().to_string(),
        Arc::new((entry.input_schema)()),
    )
    .with_title(meta.title)
    .with_annotations(annotations)
    .with_raw_output_schema(Arc::new(output))
}

pub async fn call(
    entry: &Entry,
    api: &ApiClient,
    arguments: Map<String, Value>,
    cancel: &CancellationToken,
) -> Result<Value, ToolError> {
    arguments::check(&Value::Object((entry.input_schema)()), &arguments)
        .map_err(ToolError::usage)?;
    let cx = Cx {
        api,
        longest_wait: Some(LONGEST_WAIT),
        poll: POLL,
        // Answers are plain JSON, so there is nowhere to send progress.
        report: &|_, _| Ok(()),
    };
    tokio::select! {
        answer = (entry.call)(arguments, &cx) => answer.map_err(Into::into),
        () = cancel.cancelled() => Err(ToolError::usage("The call was cancelled.")),
    }
}

impl Api for ApiClient {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Value, OpError>> {
        Box::pin(async move {
            let method = match request.method {
                Method::Get => axum::http::Method::GET,
                Method::Post => axum::http::Method::POST,
                Method::Put => axum::http::Method::PUT,
                Method::Delete => axum::http::Method::DELETE,
            };
            let key = request.idempotency_key.as_deref();
            Self::send(self, method, &request.target(), request.body.clone(), key)
                .await
                .map_err(Into::into)
        })
    }
}

impl From<ApiFailure> for OpError {
    fn from(failure: ApiFailure) -> Self {
        Self {
            status: Some(failure.status.as_u16()),
            hint: failure.hint,
            approval: failure.approval,
            ..Self::new(failure.code, failure.message)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::sync::Mutex;

    use axum::http::StatusCode;
    use oore_ops::REGISTRY;
    use serde_json::json;

    use super::*;
    use crate::mcp::exposure::{self, Exposure};

    /// Calls a daemon, and keeps the operation ID of every call.
    struct Recorder {
        base: String,
        token: String,
        /// An operation this daemon is too old to have.
        without: Option<&'static str>,
        called: Mutex<BTreeSet<String>>,
    }

    fn operation_id(method: &str, path: &str) -> String {
        let spec: Value = serde_json::from_str(crate::meta::OPENAPI_JSON).unwrap();
        let wanted: Vec<&str> = path.split('/').collect();
        let fits = |template: &str| {
            let parts: Vec<&str> = template.split('/').collect();
            parts.len() == wanted.len()
                && parts
                    .iter()
                    .zip(&wanted)
                    .all(|(part, wanted)| part.starts_with('{') || part == wanted)
        };
        let paths = spec["paths"].as_object().unwrap();
        // A fixed segment wins over a parameter in the same place.
        paths
            .iter()
            .filter(|(template, methods)| fits(template) && methods.get(method).is_some())
            .min_by_key(|(template, _)| template.matches('{').count())
            .map(|(_, methods)| methods[method]["operationId"].as_str().unwrap().to_string())
            .unwrap_or_else(|| panic!("no operation for {method} {path}"))
    }

    impl Api for Recorder {
        fn send(&self, request: Request) -> BoxFuture<'_, Result<Value, OpError>> {
            let method = format!("{:?}", request.method).to_lowercase();
            let id = operation_id(&method, &request.path);
            let missing = self.without == Some(id.as_str());
            self.called.lock().unwrap().insert(id);
            Box::pin(async move {
                let refused = |status: StatusCode| OpError {
                    status: Some(status.as_u16()),
                    ..OpError::new("refused", request.what)
                };
                if missing {
                    return Err(refused(StatusCode::NOT_FOUND));
                }
                let mut call = reqwest::Client::new()
                    .request(
                        method.to_uppercase().parse().unwrap(),
                        format!("{}{}", self.base, request.target()),
                    )
                    .bearer_auth(&self.token);
                if let Some(body) = &request.body {
                    call = call.json(body);
                }
                let response = call.send().await.unwrap();
                if !response.status().is_success() {
                    return Err(refused(response.status()));
                }
                Ok(response.json().await.unwrap())
            })
        }
    }

    /// These end in a call that needs a repository, a stored file, a store or
    /// a role, which this daemon does not have.
    const REFUSED_HERE: &[&str] = &[
        "list_workflows",
        "get_install_link",
        "run_build",
        "rerun_build",
        "retry_step",
        "share_build_with_testers",
        "halt_release",
        "resume_release",
        "update_rollout",
        "complete_release",
        "approve_release",
        "release_now",
        "retry_release",
        "promote_build",
    ];

    const STORE_ROWS: &[&str] = &[
        "INSERT INTO releases (id, project_id, build_id, artifact_id, store, track, state, \
         rollout_fraction, created_at, updated_at) \
         VALUES ('r1', 'p1', 'b1', NULL, 'google_play', 'production', 'rolling', 0.2, 0, 0)",
        "INSERT INTO project_environments (id, project_id, env_key, name, store, track, \
         created_at, updated_at) \
         VALUES ('e1', 'p1', 'production', 'Production', 'google_play', 'production', 0, 0)",
        "INSERT INTO tester_groups (id, name, created_by, created_at, updated_at) \
         VALUES ('g1', 'QA', 'dev', 0, 0)",
        "INSERT INTO version_release_notes (project_id, version_name, text, source, updated_at) \
         VALUES ('p1', '1.2', 'Old', 'manual', 0)",
        "INSERT INTO approval_requests (id, token_id, token_name, requested_by, ability, \
         gate_json, summary, method, path, body_hash, created_at, expires_at) \
         VALUES ('ap1', 't1', 'agent', 'dev', 'build', '{}', 'Start a build', 'POST', \
         '/v1/builds', '', 0, 9999999999)",
    ];

    /// Runs an operation and checks its calls and its answer against what it
    /// says about itself.
    async fn check(entry: &Entry, arguments: Value, without: Option<&'static str>) {
        let d = crate::mcp::tests::daemon().await;
        for row in STORE_ROWS {
            sqlx::query(sqlx::AssertSqlSafe(*row))
                .execute(&d.pool)
                .await
                .unwrap();
        }
        let tool = entry.meta.tool;
        let api = Recorder {
            base: d.base.clone(),
            token: d.dev.clone(),
            without,
            called: Mutex::default(),
        };
        let cx = Cx {
            api: &api,
            longest_wait: Some(Duration::from_secs(1)),
            poll: Duration::from_secs(1),
            report: &|_, _| Ok(()),
        };
        let Value::Object(arguments) = arguments else {
            panic!("{tool}: arguments are an object")
        };
        match (entry.call)(arguments, &cx).await {
            Ok(answer) => arguments::check(
                &Value::Object((entry.output_schema)()),
                answer.as_object().unwrap(),
            )
            .unwrap_or_else(|error| panic!("{tool} answers against its schema: {error}: {answer}")),
            Err(error) if REFUSED_HERE.contains(&tool) && error.status.is_some() => {}
            Err(error) => panic!("{tool}: {error:?}"),
        }
        for id in api.called.into_inner().unwrap() {
            assert!(
                entry.meta.calls.contains(&id.as_str()),
                "{tool} calls {id}, which its META does not list"
            );
        }
    }

    #[tokio::test]
    async fn operations_do_what_they_say() {
        for entry in REGISTRY {
            let arguments = match entry.meta.tool {
                "get_build" | "diagnose_build" | "wait_for_build" => json!({"build_id": "b1"}),
                "list_apps" => json!({"search": "kite"}),
                "list_pipelines" => json!({"app": "Kite"}),
                "list_workflows" | "get_store_readiness" => json!({"pipeline": "Android"}),
                "validate_pipeline_file" => json!({"yaml": "version: 9"}),
                "list_builds" => {
                    json!({"app": "Kite", "pipeline": "Android", "commit_sha": "0123456"})
                }
                "get_build_logs" => json!({"build_id": "b1", "step": "Build Android"}),
                "list_artifacts" | "get_install_link" => json!({"build_id": "b1"}),
                "run_build" => json!({"pipeline": "Android", "app": "Kite"}),
                "cancel_build" => json!({"build_id": "b3"}),
                "rerun_build" => json!({"build_id": "b1"}),
                "set_release_notes" => {
                    json!({"app": "Kite", "version_name": "1.2", "text": "Faster"})
                }
                "list_tester_groups" => json!({}),
                "share_build_with_testers" => json!({"build_id": "b1", "group": "QA"}),
                "list_releases" => json!({"app": "Kite", "state": "rolling"}),
                "get_release" => json!({"release_id": "r1"}),
                "update_rollout" => json!({"release_id": "r1", "percent": 50}),
                "pause_release" | "halt_release" | "resume_release" | "complete_release"
                | "approve_release" | "release_now" | "retry_release" => {
                    json!({"release_id": "r1"})
                }
                "promote_build" => json!({"build_id": "b1", "track": "production"}),
                "get_approval_request" => json!({"approval_request_id": "ap1"}),
                "retry_step" => json!({"build_id": "b1", "step": "publish-play"}),
                tool => panic!("add arguments for {tool} here"),
            };
            check(entry, arguments, None).await;
        }
        // Against a daemon from before the diagnosis endpoint.
        let diagnose = oore_ops::find("diagnose_build").unwrap();
        check(
            diagnose,
            json!({"build_id": "b1"}),
            Some("get_build_diagnosis"),
        )
        .await;
    }

    /// An operation that has its own tool is in that tool's calls, so the
    /// label cannot send an agent to a tool that does not read it.
    #[test]
    fn labels_name_tools_that_make_the_call() {
        let spec = crate::meta::OPENAPI_JSON.replace("\": \"", "\":\"");
        for (id, exposure) in exposure::EXPOSURE {
            if let Exposure::Tool(tool) = exposure
                && let Some(entry) = oore_ops::find(tool)
            {
                assert!(entry.meta.calls.contains(id), "{tool} never calls {id}");
            }
        }
        for entry in REGISTRY {
            for id in entry.meta.calls {
                assert!(
                    spec.contains(&format!("\"operationId\":\"{id}\"")),
                    "no operation {id}"
                );
                assert!(
                    !matches!(exposure::of(id), Some(Exposure::Never(_)))
                        || *id == "stream_build_logs",
                    "{} calls {id}, which agents may not read",
                    entry.meta.tool
                );
            }
        }
    }

    /// Every client reads the whole list before it does anything.
    #[test]
    fn the_tool_list_stays_small() {
        let tools: Vec<Tool> = REGISTRY
            .iter()
            .map(describe)
            .chain(crate::mcp::data::TOOLS.iter().cloned())
            .collect();
        assert!(tools.len() <= 40, "{} tools", tools.len());
        let size = serde_json::to_string(&tools).unwrap().len();
        assert!(size <= 40_000, "the tool list is {size} bytes");
    }
}
