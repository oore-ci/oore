//! The MCP tools. Each tool is a thin call of one or a few API operations
//! through [`ApiClient`], so permissions, token limits and audit entries
//! are the API's own.

use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool, ToolAnnotations};
use serde_json::{Value, json};

use oore_ops::{Effect as Kind, OpError};

use super::arguments;
use super::client::{ApiClient, ApiFailure};
use super::data;
use super::shape;

pub struct ToolSpec {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    pub kind: Kind,
    /// Stops or throws away work, such as cancelling a build.
    pub destructive: bool,
    /// Calling it again with the same arguments changes nothing more.
    pub idempotent: bool,
    pub schema: fn() -> Value,
}

const APP: &str = "App ID or exact app name.";
const BUILD_ID: &str = "Build ID, as list_builds or run_build returns it.";
const RELEASE_ID: &str = "Store release ID, from list_releases.";
const REASON: &str = "Why, in a sentence. Shown in the release history and audit log.";
const IDEMPOTENCY: &str =
    "Optional. Send the same key when retrying the same request, so it runs only once.";

fn object(properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false,
    })
}

fn release_schema(required: &[&str]) -> Value {
    object(
        json!({
            "release_id": {"type": "string", "description": RELEASE_ID},
            "reason": {"type": "string", "description": REASON},
            "idempotency_key": {"type": "string", "description": IDEMPOTENCY},
        }),
        required,
    )
}

macro_rules! tool {
    ($name:expr, $title:expr, $desc:expr, $kind:expr, $destr:expr, $idem:expr, $schema:expr) => {
        ToolSpec {
            name: $name,
            title: $title,
            description: $desc,
            kind: $kind,
            destructive: $destr,
            idempotent: $idem,
            schema: $schema,
        }
    };
}

pub const TOOLS: &[ToolSpec] = &[
    tool!(
        "list_releases",
        "List store releases",
        "Store releases on Google Play and the App Store: state, track, rollout and what can be done next.",
        Kind::Read,
        false,
        true,
        || object(
            json!({
                "app": {"type": "string", "description": APP},
                "build_id": {"type": "string"},
                "state": {"type": "string", "description": "Only releases in this state, such as rolling_out or in_review."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10},
            }),
            &[],
        )
    ),
    tool!(
        "get_release",
        "Get a store release",
        "One store release, with its state, the store's last answer, and its allowed actions.",
        Kind::Read,
        false,
        true,
        || object(json!({"release_id": {"type": "string"}}), &["release_id"])
    ),
    tool!(
        "list_tester_groups",
        "List tester groups",
        "The tester groups a build can be sent to, with their IDs.",
        Kind::Read,
        false,
        true,
        || object(json!({}), &[])
    ),
    tool!(
        "find_data",
        "Find other data",
        "Finds what else can be read when no other tool fits: insights and trends, app sizes, test \
         results, members, runners, feedback, store vitals, settings, the audit log and more. \
         Returns operations with their parameters, to read with read_data.",
        Kind::Read,
        false,
        true,
        || object(
            json!({
                "question": {"type": "string", "description": "What you want to know, in a few words, such as \"build success rate\"."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 20, "default": 5},
            }),
            &["question"],
        )
    ),
    tool!(
        "read_data",
        "Read other data",
        "Reads one operation that find_data returned. Changes nothing. Use a tool of its own where \
         there is one: its answer is smaller.",
        Kind::Read,
        false,
        true,
        || object(
            json!({
                "operation": {"type": "string", "description": "The operation, from find_data."},
                "parameters": {"type": "object", "additionalProperties": true, "description": "Its parameters by name, as find_data lists them. Apps, pipelines and builds go by ID."},
                "path": {"type": "string", "description": "Only this part of the answer, such as build.config_snapshot or entries.0."},
            }),
            &["operation"],
        )
    ),
    tool!(
        "set_release_notes",
        "Set release notes",
        "Saves the release notes of an app version (for testers and the stores). Replaces the saved text.",
        Kind::Build,
        false,
        true,
        || object(
            json!({
                "app": {"type": "string", "description": APP},
                "version_name": {"type": "string", "description": "App version, such as 2.4.0."},
                "text": {"type": "string", "maxLength": 4000, "description": "Notes in the default language."},
                "locales": {
                    "type": "array",
                    "description": "Other languages. Replaces the saved ones.",
                    "items": {
                        "type": "object",
                        "properties": {"locale": {"type": "string"}, "text": {"type": "string"}},
                        "required": ["locale", "text"],
                    },
                },
            }),
            &["app", "version_name", "text"],
        )
    ),
    tool!(
        "share_build_with_testers",
        "Send a build to testers",
        "Sends a build to a tester group, who get an install link. Find group IDs with list_tester_groups.",
        Kind::Build,
        false,
        false,
        || object(
            json!({
                "build_id": {"type": "string", "description": BUILD_ID},
                "group_id": {"type": "string"},
                "message": {"type": "string", "description": "A note for the testers."},
                "idempotency_key": {"type": "string", "description": IDEMPOTENCY},
            }),
            &["build_id", "group_id"],
        )
    ),
    tool!(
        "get_approval_request",
        "Get an approval request",
        "Whether a call that waits for a person's approval was approved, denied or \
         expired, and once approved, the call's answer.",
        Kind::Read,
        false,
        true,
        || object(
            json!({"approval_request_id": {"type": "string", "description": "The id a tool returned while waiting for approval."}}),
            &["approval_request_id"],
        )
    ),
    tool!(
        "pause_release",
        "Pause a store release",
        "Pauses a Google Play staged rollout where it is. Nobody new gets the update until it is resumed. Needs the release_operate ability.",
        Kind::ReleaseOperate,
        true,
        false,
        || release_schema(&["release_id"])
    ),
    tool!(
        "halt_release",
        "Halt a store release",
        "Stops a store release for good, for an update that is hurting users. Play stops serving it to anyone new; it cannot be resumed. Needs the release_operate ability.",
        Kind::ReleaseOperate,
        true,
        false,
        || release_schema(&["release_id", "reason"])
    ),
    tool!(
        "resume_release",
        "Resume a store release",
        "Resumes a paused staged rollout at its current percentage. Needs the release_manage ability.",
        Kind::ReleaseManage,
        true,
        false,
        || release_schema(&["release_id"])
    ),
    tool!(
        "update_rollout",
        "Update a rollout",
        "Sets a Google Play staged rollout to a new share of users, such as 0.2 for 20%. Leave fraction out for the release's next planned step. Needs the release_manage ability.",
        Kind::ReleaseManage,
        true,
        false,
        || object(
            json!({
                "release_id": {"type": "string", "description": RELEASE_ID},
                "fraction": {"type": "number", "exclusiveMinimum": 0, "maximum": 1, "description": "Share of users, above 0 and at most 1."},
                "reason": {"type": "string", "description": REASON},
                "idempotency_key": {"type": "string", "description": IDEMPOTENCY},
            }),
            &["release_id"],
        )
    ),
    tool!(
        "complete_release",
        "Complete a release",
        "Rolls a staged release out to every user. Needs the release_manage ability.",
        Kind::ReleaseManage,
        true,
        false,
        || release_schema(&["release_id"])
    ),
    tool!(
        "approve_release",
        "Approve a release",
        "Approves a store release that waits for a person's approval, so it goes to the store. Needs the release_manage ability.",
        Kind::ReleaseManage,
        true,
        false,
        || release_schema(&["release_id"])
    ),
    tool!(
        "promote_build",
        "Promote a build",
        "Promotes a build into an app's next environment, such as from internal testing to production, which can publish it to a store. Needs the release_manage ability.",
        Kind::ReleaseManage,
        true,
        false,
        || object(
            json!({
                "app": {"type": "string", "description": APP},
                "build_id": {"type": "string", "description": BUILD_ID},
                "environment": {"type": "string", "description": "Environment ID, key or exact name to promote into."},
                "reason": {"type": "string", "description": REASON},
                "idempotency_key": {"type": "string", "description": IDEMPOTENCY},
            }),
            &["app", "build_id", "environment"],
        )
    ),
];

pub fn find(name: &str) -> Option<&'static ToolSpec> {
    TOOLS.iter().find(|tool| tool.name == name)
}

/// The MCP description of a tool.
pub fn describe(spec: &ToolSpec) -> Tool {
    let schema: JsonObject = match (spec.schema)() {
        Value::Object(map) => map,
        _ => JsonObject::new(),
    };
    let annotations = ToolAnnotations::new()
        .read_only(spec.kind == Kind::Read)
        .destructive(spec.destructive)
        .idempotent(spec.idempotent)
        .open_world(false);
    let tool = Tool::new(spec.name, spec.description, std::sync::Arc::new(schema))
        .with_title(spec.title)
        .with_annotations(annotations);
    // What read_data answers depends on the operation, so no schema fits.
    let Some(Value::Object(mut output)) = output_schema(spec.name) else {
        return tool;
    };
    if spec.kind != Kind::Read {
        allow_waiting(&mut output);
    }
    tool.with_raw_output_schema(std::sync::Arc::new(output))
}

/// Any call that acts may be held for a person's approval ("ask a person
/// first"); its answer then has only the waiting fields, so none of the
/// tool's own fields can be required.
pub(super) fn allow_waiting(output: &mut JsonObject) {
    if let Some(Value::Object(properties)) = output.get_mut("properties") {
        properties.insert(
            "waiting_for_approval".into(),
            json!({"type": "boolean", "description": "Nothing was done yet."}),
        );
        properties.insert("approval_request".into(), json!({"type": "object"}));
        properties
            .entry("next")
            .or_insert(json!({"type": "string"}));
    }
    output.insert("required".into(), json!([]));
}

/// What a tool answers. Loose on purpose: the main fields are named and
/// typed, and the API may add more.
fn output_schema(name: &str) -> Option<Value> {
    let array = |description: &str| json!({"type": "array", "description": description, "items": {"type": "object"}});
    let (properties, required): (Value, &[&str]) = match name {
        "list_releases" => (
            json!({"releases": array("Store releases."), "total": {"type": "integer"}}),
            &["releases"],
        ),
        "get_release" => (
            json!({"id": {"type": "string"}, "state": {"type": "string"}, "allowed_actions": {"type": "array", "items": {"type": "string"}}}),
            &["id", "state"],
        ),
        "list_tester_groups" => (
            json!({"groups": array("Groups: id, name, member_count.")}),
            &["groups"],
        ),
        "get_approval_request" => (
            json!({"id": {"type": "string"}, "status": {"type": "string", "description": "pending, running, approved, failed, denied or expired."}, "result": {"type": "object"}, "next": {"type": "string"}}),
            &["id", "status"],
        ),
        "pause_release" | "halt_release" | "resume_release" | "update_rollout"
        | "complete_release" | "approve_release" | "promote_build" => (
            json!({
                "release": {"type": "object", "description": "The release after the action: state, rollout_fraction, allowed_actions."},
                "promotion": {"type": "object", "description": "promote_build: the promotion and its status."},
            }),
            &[],
        ),
        "share_build_with_testers" => (
            json!({"share_id": {"type": "string"}, "group_name": {"type": "string"}, "recipients": {"type": "integer"}}),
            &[],
        ),
        "find_data" => (
            json!({
                "found": array("Operations: operation, what, parameters, required, returns. Those with use_tool have their own tool."),
                "also_readable": {"type": "array", "items": {"type": "string"}, "description": "Every other readable operation, by name."},
                "next": {"type": "string"},
            }),
            &["found", "also_readable"],
        ),
        _ => return None,
    };
    Some(json!({"type": "object", "properties": properties, "required": required}))
}

/// The code of a call that needs the `read_admin` ability.
pub const ADMIN_READ_NOT_ALLOWED: &str = "admin_read_not_allowed";

/// A tool failure, shown to the agent as the tool's result.
#[derive(Debug)]
pub struct ToolError {
    pub message: String,
    pub code: String,
    pub status: Option<u16>,
    pub hint: Option<String>,
    /// The call waits for a person's approval; not a failure.
    pub approval: Option<Value>,
}

impl ToolError {
    pub fn usage(message: impl Into<String>) -> Self {
        Self::new("invalid_arguments", message, None, None)
    }

    fn new(
        code: &str,
        message: impl Into<String>,
        status: Option<u16>,
        hint: Option<&str>,
    ) -> Self {
        Self {
            message: message.into(),
            code: code.into(),
            status,
            hint: hint.map(Into::into),
            approval: None,
        }
    }

    pub fn admin_read_not_allowed() -> Self {
        Self::new(
            ADMIN_READ_NOT_ALLOWED,
            "This is admin data, and the token may not read it.",
            Some(403),
            Some(
                "A person gives a token the read_admin ability when making it, or ticks it when connecting the app.",
            ),
        )
    }

    pub fn rate_limited() -> Self {
        Self::new(
            "rate_limited",
            "Too many tool calls in the last minute.",
            Some(429),
            Some("Wait a minute, then go on. To follow a build use wait_for_build."),
        )
    }

    fn not_found(message: impl Into<String>, hint: &str) -> Self {
        Self::new("not_found", message, Some(404), Some(hint))
    }

    fn ambiguous(message: impl Into<String>, hint: &str) -> Self {
        Self::new("ambiguous", message, None, Some(hint))
    }

    pub fn into_result(self) -> CallToolResult {
        if let Some(approval) = self.approval {
            let body = waiting_for_approval(&approval);
            let mut result = CallToolResult::success(vec![
                ContentBlock::text(body["next"].as_str().unwrap_or_default()),
                ContentBlock::text(body.to_string()),
            ]);
            result.structured_content = Some(body);
            return result;
        }
        let mut body = json!({"error": self.message, "code": self.code});
        if let Some(status) = self.status {
            body["status"] = json!(status);
        }
        if let Some(hint) = self.hint {
            body["hint"] = json!(hint);
        }
        // No structured content: it would have to match the success schema.
        CallToolResult::error(vec![ContentBlock::text(body.to_string())])
    }
}

impl From<OpError> for ToolError {
    fn from(error: OpError) -> Self {
        let hint = error.hint.or_else(|| match error.status {
            Some(401) => Some(
                "The token is missing, expired or revoked. Create a new API token in Oore.".into(),
            ),
            Some(403) => Some("This token or its owner may not do this.".into()),
            _ => None,
        });
        Self {
            message: error.message,
            code: error.code,
            status: error.status,
            hint: hint.map(|hint| oore_ops::name_operations(&hint, |meta| meta.tool.to_string())),
            approval: error.approval,
        }
    }
}

impl From<ApiFailure> for ToolError {
    fn from(failure: ApiFailure) -> Self {
        OpError::from(failure).into()
    }
}

type ToolResult = Result<Value, ToolError>;

/// A call held for a person's approval ("ask a person first"), told to the
/// agent plainly. Not an error: the call runs once a person approves it.
/// `approval` is the API's 202 body, an `ApprovalRequest`.
fn waiting_for_approval(approval: &Value) -> Value {
    let id = approval.get("id").and_then(Value::as_str).unwrap_or("");
    let mut next =
        format!("Waiting for a person to approve. Nothing was done yet. Approval request {id}");
    if let Some(url) = approval.get("url").and_then(Value::as_str) {
        next.push_str(&format!(", {url}"));
    }
    next.push_str(". Ask again with get_approval_request.");
    json!({
        "waiting_for_approval": true,
        "approval_request": shape::approval(approval),
        "next": next,
    })
}

/// Arguments of one call.
struct Args<'a>(&'a JsonObject);

impl Args<'_> {
    fn opt_str(&self, name: &str) -> Result<Option<String>, ToolError> {
        match self.0.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) => {
                let value = value.trim();
                Ok((!value.is_empty()).then(|| value.to_string()))
            }
            Some(_) => Err(ToolError::usage(format!("{name} must be a string"))),
        }
    }

    fn str(&self, name: &str) -> Result<String, ToolError> {
        self.opt_str(name)?
            .ok_or_else(|| ToolError::usage(format!("{name} is required")))
    }

    fn opt_int(&self, name: &str) -> Result<Option<i64>, ToolError> {
        match self.0.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_i64()
                .map(Some)
                .ok_or_else(|| ToolError::usage(format!("{name} must be a whole number"))),
        }
    }

    fn limit(&self, name: &str, default: i64, max: i64) -> Result<i64, ToolError> {
        Ok(self.opt_int(name)?.unwrap_or(default).clamp(1, max))
    }

    fn raw(&self, name: &str) -> Option<&Value> {
        self.0.get(name).filter(|value| !value.is_null())
    }
}

fn enc(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

/// Builds a query string from the values that are set.
fn query(pairs: &[(&str, Option<String>)]) -> String {
    let parts: Vec<String> = pairs
        .iter()
        .filter_map(|(key, value)| value.as_ref().map(|value| format!("{key}={}", enc(value))))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

fn pick_unique_by_name(
    found: &Value,
    list_key: &str,
    value: &str,
    missing_msg: String,
    missing_hint: &str,
    ambiguous_msg: String,
    ambiguous_hint: &str,
) -> Result<Value, ToolError> {
    let matches: Vec<Value> = list(found, list_key)
        .into_iter()
        .filter(|item| {
            item.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(value))
        })
        .collect();
    match matches.len() {
        1 => Ok(matches.into_iter().next().unwrap_or_default()),
        0 => Err(ToolError::not_found(missing_msg, missing_hint)),
        _ => Err(ToolError::ambiguous(ambiguous_msg, ambiguous_hint)),
    }
}

/// Finds an app by ID, or by its exact name.
async fn resolve_app(api: &ApiClient, value: &str) -> Result<Value, ToolError> {
    match api.get(&format!("/v1/projects/{}", enc(value))).await {
        Ok(detail) => return Ok(inner(detail, "project")),
        Err(failure) if failure.status.as_u16() == 404 => {}
        Err(failure) => return Err(failure.into()),
    }
    let found = api
        .get(&format!("/v1/projects?search={}&limit=100", enc(value)))
        .await?;
    pick_unique_by_name(
        &found,
        "projects",
        value,
        format!("No app with the ID or name {value:?}."),
        "Call list_apps to see the apps you can reach.",
        format!("More than one app is named {value:?}."),
        "Pass the app ID from list_apps.",
    )
}

async fn resolve_app_id(api: &ApiClient, value: &str) -> Result<String, ToolError> {
    let app = resolve_app(api, value).await?;
    app.get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| ToolError::usage("The app has no ID"))
}

/// Single-item answers wrap the item, such as `{"build": {...}}`.
fn inner(mut detail: Value, key: &str) -> Value {
    match detail.get_mut(key) {
        Some(item) if item.is_object() => item.take(),
        _ => detail,
    }
}

fn id_of(value: &Value) -> String {
    value
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn list(value: &Value, key: &str) -> Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Runs one tool.
pub async fn call(
    spec: &ToolSpec,
    api: &ApiClient,
    arguments: &JsonObject,
    may_read_admin: bool,
) -> ToolResult {
    arguments::check(&(spec.schema)(), arguments).map_err(ToolError::usage)?;
    let args = Args(arguments);
    match spec.name {
        "find_data" => {
            let limit = args.limit("limit", 5, 20)?;
            Ok(data::find(
                &args.str("question")?,
                limit as usize,
                may_read_admin,
            ))
        }
        "read_data" => {
            let none = JsonObject::new();
            data::read(
                api,
                &args.str("operation")?,
                args.raw("parameters")
                    .and_then(Value::as_object)
                    .unwrap_or(&none),
                args.opt_str("path")?.as_deref(),
                may_read_admin,
            )
            .await
        }
        "list_releases" => {
            let app_id = match args.opt_str("app")? {
                Some(app) => Some(resolve_app_id(api, &app).await?),
                None => None,
            };
            let limit = args.limit("limit", 10, 50)?;
            let found = api
                .get(&format!(
                    "/v1/releases{}",
                    query(&[
                        ("project_id", app_id),
                        ("build_id", args.opt_str("build_id")?),
                        ("state", args.opt_str("state")?),
                        ("limit", Some(limit.to_string())),
                    ])
                ))
                .await?;
            let releases: Vec<Value> = list(&found, "releases")
                .iter()
                .map(shape::release)
                .collect();
            Ok(
                json!({"releases": releases, "total": found.get("total").cloned().unwrap_or(json!(releases.len()))}),
            )
        }
        "get_release" => {
            let release = api
                .get(&format!("/v1/releases/{}", enc(&args.str("release_id")?)))
                .await?;
            let mut result = shape::release(release.get("release").unwrap_or(&Value::Null));
            if let Some(history) = release.get("history").and_then(Value::as_array) {
                let recent: Vec<Value> = history.iter().rev().take(5).cloned().collect();
                result["recent_history"] = json!(recent);
            }
            Ok(result)
        }
        "list_tester_groups" => {
            let found = api.get("/v1/tester-groups").await?;
            let groups: Vec<Value> = list(&found, "groups")
                .iter()
                .map(shape::tester_group)
                .collect();
            Ok(json!({"groups": groups}))
        }
        "pause_release" => release_action(api, &args, "pause").await,
        "halt_release" => release_action(api, &args, "halt").await,
        "resume_release" => release_action(api, &args, "resume").await,
        "update_rollout" => release_action(api, &args, "raise").await,
        "complete_release" => release_action(api, &args, "complete").await,
        "approve_release" => release_action(api, &args, "approve").await,
        "promote_build" => {
            let app_id = resolve_app_id(api, &args.str("app")?).await?;
            let wanted = args.str("environment")?;
            let found = api
                .get(&format!("/v1/projects/{}/environments", enc(&app_id)))
                .await?;
            let environment = list(&found, "environments")
                .into_iter()
                .find(|env| {
                    ["id", "key", "name"].iter().any(|field| {
                        env.get(*field).and_then(Value::as_str) == Some(wanted.as_str())
                    })
                })
                .ok_or_else(|| {
                    ToolError::usage(format!(
                        "No environment {wanted} in this app. Environments: {}",
                        list(&found, "environments")
                            .iter()
                            .filter_map(|env| env.get("name").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                })?;
            let mut body =
                json!({"build_id": args.str("build_id")?, "environment_id": id_of(&environment)});
            if let Some(reason) = args.opt_str("reason")? {
                body["reason"] = json!(reason);
            }
            let answer = api
                .post_idempotent(
                    &format!("/v1/projects/{}/promotions", enc(&app_id)),
                    Some(body),
                    Some(&idempotency_key(&args)?),
                )
                .await?;
            Ok(
                json!({"promotion": answer, "next": "Follow the release with get_release or list_releases."}),
            )
        }
        "set_release_notes" => {
            let app_id = resolve_app_id(api, &args.str("app")?).await?;
            let mut body = json!({"text": args.str("text")?});
            if let Some(locales) = args.raw("locales") {
                body["locales"] = locales.clone();
            }
            Ok(api
                .put(
                    &format!(
                        "/v1/projects/{}/release-notes/{}",
                        enc(&app_id),
                        enc(&args.str("version_name")?)
                    ),
                    body,
                )
                .await?)
        }
        "share_build_with_testers" => {
            let mut body = json!({"group_id": args.str("group_id")?});
            if let Some(message) = args.opt_str("message")? {
                body["message"] = json!(message);
            }
            let share = api
                .post_idempotent(
                    &format!("/v1/builds/{}/shares", enc(&args.str("build_id")?)),
                    Some(body),
                    args.opt_str("idempotency_key")?.as_deref(),
                )
                .await?;
            let recipients = share
                .get("recipients")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Ok(json!({
                "share_id": share.get("id"),
                "group_name": share.get("group_name"),
                "recipients": recipients,
                "sent_at": share.get("sent_at"),
            }))
        }
        "get_approval_request" => {
            let found = api
                .get(&format!(
                    "/v1/approval-requests/{}",
                    enc(&args.str("approval_request_id")?)
                ))
                .await?;
            let mut out = shape::approval(&found);
            let next = match found.get("status").and_then(Value::as_str) {
                Some("pending") => "Still waiting for a person. Ask again in a minute or two.",
                Some("running") => "Approved and running now. Ask again in a few seconds.",
                Some("approved") => "Approved. result holds the call's answer.",
                Some("failed") => "Approved, but the call could not run. result says why.",
                Some("denied") => "A person said no. Do not send the call again unless asked.",
                _ => "Nobody answered in time. Send the call again to ask again.",
            };
            out["next"] = json!(next);
            Ok(out)
        }
        other => Err(ToolError::usage(format!("Unknown tool {other}"))),
    }
}

/// The caller's idempotency key, or a new one so the API still records
/// the call once.
fn idempotency_key(args: &Args<'_>) -> Result<String, ToolError> {
    Ok(args
        .opt_str("idempotency_key")?
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()))
}

async fn release_action(api: &ApiClient, args: &Args<'_>, action: &str) -> ToolResult {
    let mut body = json!({});
    if let Some(reason) = args.opt_str("reason")? {
        body["reason"] = json!(reason);
    }
    if action == "raise"
        && let Some(fraction) = args.raw("fraction")
    {
        let fraction = fraction
            .as_f64()
            .filter(|f| *f > 0.0 && *f <= 1.0)
            .ok_or_else(|| {
                ToolError::usage(
                    "fraction must be a number above 0 and at most 1, such as 0.2 for 20%",
                )
            })?;
        body["fraction"] = json!(fraction);
    }
    let answer = api
        .post_idempotent(
            &format!("/v1/releases/{}/{action}", enc(&args.str("release_id")?)),
            Some(body),
            Some(&idempotency_key(args)?),
        )
        .await?;
    Ok(json!({
        "release": shape::release(&answer),
        "next": "Check the release with get_release. The store can take a few minutes to show the change.",
    }))
}

/// What an agent is told when the API answers `status` with `body`, if the
/// call is held for a person's approval.
#[cfg(test)]
pub(super) fn waiting_for_approval_for_tests(status: u16, body: &Value) -> Option<Value> {
    super::client::held_for_approval(
        axum::http::StatusCode::from_u16(status).ok()?,
        &serde_json::to_vec(body).ok()?,
    )
    .map(|approval| waiting_for_approval(&approval))
}
