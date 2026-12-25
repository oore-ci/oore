//! What agents may read over MCP, one label per API operation that reads.
//!
//! Every `GET` needs a label, and a test fails without one, so a new
//! endpoint is out of reach until someone decides. Operations that change
//! something are reachable only through a tool of their own.
//!
//! Before giving an operation [`Exposure::Read`] or [`Exposure::AdminRead`],
//! check that it changes nothing, not even an audit entry, and returns no
//! secret. A test finds the fields that look like one.

/// How an agent reaches an API operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exposure {
    /// Through this tool.
    Tool(&'static str),
    /// Readable by any token that may read.
    Read,
    /// Readable only with separate consent: people, settings, the audit log
    /// and the names of secrets.
    AdminRead,
    /// Not over MCP, and why.
    Never(&'static str),
}

use Exposure::{AdminRead, Never, Read, Tool};

/// The label of each operation, by operation ID.
pub const EXPOSURE: &[(&str, Exposure)] = &[
    ("list_scoped_download_tokens", Read),
    ("list_build_actors", Read),
    ("get_build_insights", Read),
    ("get_build_trends", Read),
    ("get_build", Read),
    ("get_build_analysis", Read),
    ("get_build_explanation", Read),
    ("get_build_failure_hint", Read),
    ("list_build_feedback", Read),
    ("list_build_installs", Read),
    ("get_build_rehearsal", Read),
    ("list_build_shares", Read),
    ("get_build_size_report", Read),
    ("get_build_test_results", Read),
    ("list_recent_feedback", Read),
    ("list_source_repositories", Read),
    ("list_integrations", Read),
    ("list_local_git_integrations", Read),
    ("get_integration", Read),
    ("list_installations", Read),
    ("list_repositories", Read),
    ("get_instance_meta", Read),
    ("list_operator_incidents", Read),
    ("list_all_pipelines", Read),
    ("get_pipeline", Read),
    ("get_pipeline_android_signing", Read),
    ("get_pipeline_ios_signing", Read),
    ("list_pipeline_ios_devices", Read),
    ("get_pipeline_app_store_publish", Read),
    ("get_pipeline_google_play_publish", Read),
    ("list_pipeline_workflow_settings", Read),
    ("get_project", Read),
    ("detect_project_app", Read),
    ("list_project_artifacts", Read),
    ("preview_build_changelog", Read),
    ("list_project_environments", Read),
    ("get_promotion_readiness", Read),
    ("list_project_members", Read),
    ("list_project_member_candidates", Read),
    ("get_release_notes", Read),
    ("draft_release_notes", Read),
    ("list_repository_config_files", Read),
    ("discover_repository_workflows", Read),
    ("get_project_retention", Read),
    ("list_signing_identities", Read),
    ("list_expiring_signing", Read),
    ("get_project_stores", Read),
    ("get_project_firebase", Read),
    ("get_project_version_use", Read),
    ("list_release_events", Read),
    ("list_release_freezes", Read),
    ("get_release", Read),
    ("get_release_calendar", Read),
    ("list_runners", Read),
    ("get_runner", Read),
    ("get_store_vitals", Read),
    ("get_me", Read),
    ("get_weekly_digest", Read),
    ("get_inbox", Read),
    ("get_notification_preferences", Read),
    ("list_api_tokens", AdminRead),
    ("list_app_store_connect_keys", AdminRead),
    ("list_audit_logs", AdminRead),
    ("get_audit_log_activity", AdminRead),
    ("list_pipeline_secrets", AdminRead),
    ("list_project_secrets", AdminRead),
    ("list_instance_secrets", AdminRead),
    ("list_instance_credentials", AdminRead),
    ("list_project_credentials", AdminRead),
    ("get_ai_settings", AdminRead),
    ("get_artifact_storage_settings", AdminRead),
    ("get_external_access_network_settings", AdminRead),
    ("get_external_access_oidc", AdminRead),
    ("get_external_access_trusted_proxy_settings", AdminRead),
    ("list_notification_channels", AdminRead),
    ("get_notification_channel", AdminRead),
    ("list_notification_deliveries", AdminRead),
    ("get_instance_preferences", AdminRead),
    ("get_retention_policy", AdminRead),
    ("get_retention_last_cleanup", AdminRead),
    ("get_runtime_update_status", AdminRead),
    ("get_runtime_update_preflight", AdminRead),
    ("list_users", AdminRead),
    ("list_user_projects", AdminRead),
    ("get_approval_request", Tool("get_approval_request")),
    ("create_artifact_install_link", Tool("get_install_link")),
    ("list_builds", Tool("list_builds")),
    ("list_artifacts", Tool("list_artifacts")),
    ("cancel_build", Tool("cancel_build")),
    ("get_build_diagnosis", Tool("diagnose_build")),
    ("get_build_logs", Tool("get_build_logs")),
    ("rerun_build", Tool("rerun_build")),
    ("retry_build_step", Tool("retry_step")),
    ("send_build_to_group", Tool("share_build_with_testers")),
    ("validate_pipeline", Tool("validate_pipeline_file")),
    (
        "get_pipeline_publish_readiness",
        Tool("get_store_readiness"),
    ),
    ("list_pipeline_workflows", Tool("list_workflows")),
    ("list_projects", Tool("list_apps")),
    ("create_build", Tool("run_build")),
    ("list_pipelines", Tool("list_pipelines")),
    ("promote_build", Tool("promote_build")),
    ("update_release_notes", Tool("set_release_notes")),
    ("list_releases", Tool("list_releases")),
    ("approve_release", Tool("approve_release")),
    ("complete_release", Tool("complete_release")),
    ("halt_release", Tool("halt_release")),
    ("pause_release", Tool("pause_release")),
    ("raise_release", Tool("update_rollout")),
    ("resume_release", Tool("resume_release")),
    ("release_now_release", Tool("release_now")),
    ("retry_release", Tool("retry_release")),
    ("list_tester_groups", Tool("list_tester_groups")),
    ("healthz", Never("health check for the host")),
    ("download_via_scoped_token", Never("a signed download link")),
    (
        "download_local_artifact_install",
        Never("a signed download link"),
    ),
    ("get_ios_install_manifest", Never("a signed download link")),
    ("metrics", Never("metrics for the host")),
    ("readyz", Never("health check for the host")),
    (
        "list_approval_requests",
        Never(
            "a held call's answer can hold a credential; get_approval_request gives a caller its own",
        ),
    ),
    (
        "download_via_scoped_token_v1",
        Never("a signed download link"),
    ),
    ("download_local_artifact", Never("a signed download link")),
    (
        "get_ios_install_manifest_v1",
        Never("a signed download link"),
    ),
    (
        "download_local_artifact_legacy",
        Never("a signed download link"),
    ),
    ("get_device_login", Never("sign-in")),
    ("oidc_start", Never("sign-in")),
    ("get_build_feedback_screenshot", Never("an image")),
    (
        "stream_build_logs",
        Never("an endless stream; get_build_logs reads the log"),
    ),
    (
        "get_device_registration",
        Never("for the phone being registered"),
    ),
    ("stream_events", Never("an endless stream")),
    ("repository_avatar", Never("an image")),
    ("get_project_logo_image", Never("an image")),
    ("list_project_logos", Never("addresses of images")),
    ("github_callback", Never("browser page")),
    ("github_create_page", Never("browser page")),
    ("github_installed", Never("browser page")),
    ("gitlab_callback", Never("browser page")),
    (
        "browse_local_git_directories",
        Never("lists folders of the host"),
    ),
    ("get_mcp_oauth_request", Never("sign-in")),
    (
        "get_openapi_spec",
        Never("the contract itself; find_data searches it"),
    ),
    (
        "list_latest_install_links",
        Never("links anyone can install from"),
    ),
    ("get_setup_status", Never("instance setup")),
    (
        "get_job_status",
        Never("for runners; carries signing files and secrets"),
    ),
    (
        "get_job_android_signing",
        Never("for runners; carries signing files and secrets"),
    ),
    (
        "gitlab_checkout_discovery",
        Never("for runners; carries signing files and secrets"),
    ),
    (
        "get_job_ios_signing",
        Never("for runners; carries signing files and secrets"),
    ),
    (
        "get_job_publish_plan",
        Never("for runners; carries signing files and secrets"),
    ),
    (
        "get_job_retry_artifacts",
        Never("for runners; carries signing files and secrets"),
    ),
    (
        "get_job_secrets",
        Never("for runners; carries signing files and secrets"),
    ),
    (
        "get_external_access_preflight",
        Never("runs checks and writes to the audit log"),
    ),
    ("get_setup_summary", Never("instance setup")),
    ("get_web_push_config", Never("for the browser")),
];

/// The label of an operation, or `None` for one that changes something and
/// has no tool.
pub fn of(operation_id: &str) -> Option<Exposure> {
    EXPOSURE
        .iter()
        .find(|(id, _)| *id == operation_id)
        .map(|(_, exposure)| *exposure)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;

    use super::*;

    /// Fields that look like secrets or can hold anything, and why each is
    /// safe to read. Named as `Schema.field`.
    const REVIEWED: &[(&str, &str)] = &[
        (
            "AiSettings.api_key_last4",
            "four characters, to tell keys apart",
        ),
        ("AndroidSigningProfile.keystore_checksum", "a checksum"),
        ("AndroidSigningProfile.keystore_filename", "a file name"),
        (
            "Artifact.metadata",
            "what the runner read from the file, such as version and signing team",
        ),
        ("AuditLogEntry.token_id", "an ID, not the token"),
        ("AuditLogEntry.token_name", "a name"),
        (
            "Build.config_snapshot",
            "the pipeline settings the build ran with; secrets by name only",
        ),
        ("Build.trigger_token_id", "an ID, not the token"),
        ("Build.trigger_token_name", "a name"),
        (
            "GetExternalAccessOidcResponse.authorization_endpoint",
            "an address",
        ),
        ("GetExternalAccessOidcResponse.token_endpoint", "an address"),
        (
            "GooglePlayCredentialsTestResponse.service_account_secret",
            "the secret's name",
        ),
        (
            "GooglePlayPublishConfig.service_account_secret",
            "the secret's name",
        ),
        (
            "PipelineIosSigningResponse.api_key_id",
            "an ID; the key itself is never returned",
        ),
        ("PipelineIosSigningResponse.p12_filename", "a file name"),
        (
            "PipelineIosSigningResponse.p12_fingerprint",
            "a certificate fingerprint",
        ),
        ("Project.settings", "app settings every member sees"),
        (
            "ProjectFirebaseConnection.service_account_secret",
            "the secret's name",
        ),
        (
            "ProjectGooglePlayConnection.service_account_secret",
            "the secret's name",
        ),
        ("Runner.capabilities", "the runner's tools and versions"),
    ];

    fn spec() -> Value {
        serde_json::from_str(crate::meta::OPENAPI_JSON).unwrap()
    }

    /// `(method, operation)` of every operation.
    fn operations(spec: &Value) -> Vec<(&str, &Value)> {
        spec["paths"]
            .as_object()
            .unwrap()
            .values()
            .flat_map(|methods| methods.as_object().unwrap())
            .filter(|(_, operation)| operation["operationId"].is_string())
            .map(|(method, operation)| (method.as_str(), operation))
            .collect()
    }

    fn id(operation: &Value) -> &str {
        operation["operationId"].as_str().unwrap()
    }

    #[test]
    fn every_read_has_one_label() {
        let spec = spec();
        let operations = operations(&spec);
        let unlabelled: Vec<&str> = operations
            .iter()
            .filter(|(method, operation)| *method == "get" && of(id(operation)).is_none())
            .map(|(_, operation)| id(operation))
            .collect();
        assert!(
            unlabelled.is_empty(),
            "decide in mcp/exposure.rs whether agents may read {unlabelled:?}"
        );

        let known: BTreeSet<&str> = operations.iter().map(|(_, o)| id(o)).collect();
        let labelled: BTreeSet<&str> = EXPOSURE.iter().map(|(id, _)| *id).collect();
        assert_eq!(
            labelled.len(),
            EXPOSURE.len(),
            "an operation has two labels"
        );
        let gone: Vec<_> = labelled.difference(&known).collect();
        assert!(gone.is_empty(), "no such operation: {gone:?}");
    }

    #[test]
    fn tool_labels_name_a_tool() {
        for (operation, exposure) in EXPOSURE {
            if let Tool(tool) = exposure {
                assert!(
                    crate::mcp::data::tool(tool).is_some() || oore_ops::find(tool).is_some(),
                    "{operation} names {tool}, which is not a tool"
                );
            }
        }
    }

    #[test]
    fn readable_answers_are_json_without_secrets() {
        let spec = spec();
        let mut found = BTreeSet::new();
        for (_, operation) in operations(&spec) {
            if !matches!(of(id(operation)), Some(Read | AdminRead)) {
                continue;
            }
            let schema = &operation["responses"]["200"]["content"]["application/json"]["schema"];
            assert!(
                schema.is_object(),
                "{} does not answer with JSON",
                id(operation)
            );
            suspicious(
                &spec,
                schema,
                id(operation),
                &mut BTreeSet::new(),
                &mut found,
            );
        }
        let reviewed: BTreeSet<String> = REVIEWED.iter().map(|(f, _)| (*f).to_string()).collect();
        let new: Vec<_> = found.difference(&reviewed).collect();
        assert!(
            new.is_empty(),
            "these readable fields may hold a secret; check them, then label the operation \
             Never or add the field to REVIEWED: {new:#?}"
        );
        let stale: Vec<_> = reviewed.difference(&found).collect();
        assert!(stale.is_empty(), "no longer readable: {stale:?}");
    }

    /// Adds the fields under `schema` that are named like a secret and hold
    /// text, or that may hold anything.
    fn suspicious<'a>(
        spec: &'a Value,
        schema: &'a Value,
        owner: &str,
        seen: &mut BTreeSet<&'a str>,
        found: &mut BTreeSet<String>,
    ) {
        if let Some(reference) = schema["$ref"].as_str() {
            let name = reference.rsplit('/').next().unwrap();
            if seen.insert(name) {
                suspicious(
                    spec,
                    &spec["components"]["schemas"][name],
                    name,
                    seen,
                    found,
                );
            }
            return;
        }
        for key in ["allOf", "oneOf", "anyOf"] {
            for part in schema[key].as_array().into_iter().flatten() {
                suspicious(spec, part, owner, seen, found);
            }
        }
        for (field, value) in schema["properties"].as_object().into_iter().flatten() {
            let name = format!("{owner}.{field}");
            if (looks_secret(field) && holds_text(value)) || is_open(value) {
                found.insert(name.clone());
            }
            suspicious(spec, value, &name, seen, found);
        }
        for key in ["items", "additionalProperties"] {
            if schema[key].is_object() {
                suspicious(spec, &schema[key], owner, seen, found);
            }
        }
    }

    fn looks_secret(field: &str) -> bool {
        [
            "secret",
            "password",
            "passphrase",
            "token",
            "private",
            "credential",
            "api_key",
            "_pem",
            "p12",
            "p8",
            "keystore",
            "cookie",
            "authorization",
        ]
        .iter()
        .any(|word| field.contains(word))
    }

    fn has_type(schema: &Value, wanted: &str) -> bool {
        match &schema["type"] {
            Value::String(kind) => kind == wanted,
            Value::Array(kinds) => kinds.iter().any(|kind| kind == wanted),
            _ => false,
        }
    }

    fn holds_text(schema: &Value) -> bool {
        has_type(schema, "string") || has_type(&schema["items"], "string")
    }

    /// Whether the schema says nothing about what the value holds.
    fn is_open(schema: &Value) -> bool {
        let Some(keys) = schema.as_object() else {
            return false;
        };
        let described = ["$ref", "allOf", "oneOf", "anyOf", "properties", "enum"]
            .iter()
            .any(|key| keys.contains_key(*key));
        !described
            && (!keys.contains_key("type")
                || (has_type(schema, "object") && !schema["additionalProperties"].is_object()))
    }
}
