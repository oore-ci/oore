//! The MCP server: `POST /mcp`, so agents in Claude Code, Cursor, VS Code
//! and other MCP clients can use Oore as a set of tools.
//!
//! - Protocol: MCP revision 2026-07-28 (stateless Streamable HTTP, one POST
//!   per request), through the official Rust SDK `rmcp`. Clients on older
//!   revisions are served statelessly too.
//! - Sign-in: `Authorization: Bearer <API token>` (a sign-in session token
//!   works as well, for `oore mcp` on a signed-in machine). Hosted chat
//!   clients get an API token through OAuth instead (see [`oauth`]); without
//!   a valid token `/mcp` answers 401 with the protected resource metadata
//!   URL.
//! - Off until an owner turns on `mcp_enabled`. While it is off the route
//!   answers 404, as if it did not exist.
//! - Every tool sends ordinary API requests through the daemon's own router
//!   with the caller's credentials (see [`client`]), so permissions, token
//!   limits and audit entries are exactly the API's.

mod answer;
mod arguments;
mod client;
pub(crate) use client::McpInternalCall;
mod data;
mod exposure;
mod extras;
mod find;
pub mod oauth;
mod ops;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use oore_ops::{Effect, REGISTRY};
use rmcp::ServerHandler;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, GetPromptRequestParams,
    GetPromptResponse, Implementation, ListPromptsResult, ListResourcesResult, ListToolsResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::transport::streamable_http_server::session::never::NeverSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tower::ServiceExt;

use crate::AppState;
use crate::extractors::authenticate_bearer;
use crate::session::{Ability, SessionInfo, TokenGrant};
use crate::util::{
    ApiFailure, api_err, extract_bearer, forbidden, map_store_error, not_found, now_unix,
};

use answer::ToolError;
use client::ApiClient;

/// The path of the MCP endpoint.
pub const PATH: &str = "/mcp";

/// Largest MCP request body. Tool arguments are small; a pipeline file to
/// validate is the biggest.
const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// Tool calls per API token (or per person, for a sign-in session) per
/// window. Far more than an agent at work needs, and few enough that one
/// stuck in a loop does not slow the instance down.
const MAX_CALLS: usize = 240;
const CALLS_WINDOW_SECS: i64 = 60;

const INSTRUCTIONS: &str = "Oore builds, tests and ships mobile apps. Apps are Oore projects; each has \
pipelines that build it. To look into a failed build call diagnose_build; to follow a build call \
wait_for_build repeatedly until done is true. Apps, pipelines and builds go by name or number, \
such as Kite, Kite/Android and Kite#12. The tools are only part of what Oore does: call find with \
what you want to do for everything else, and for guides to signing, stores, secrets and testers.";

/// Adds `POST /mcp` to the finished router. Call it last, so tool calls go
/// through every layer the API has.
pub fn mount(router: Router, state: Arc<AppState>) -> Router {
    let api = router.clone();
    let handler = OoreMcp {
        api,
        calls: Arc::default(),
    };
    let mut config = StreamableHttpServerConfig::default();
    // Sessions are gone in 2026-07-28; older clients are served statelessly
    // as well, so nothing is kept between requests.
    config.legacy_session_mode = false;
    config.json_response = true;
    config.sse_keep_alive = None;
    // Host and Origin are checked in `entry`, against the request itself.
    config.allowed_hosts = Vec::new();
    config.max_request_body_bytes = MAX_REQUEST_BYTES;
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        Arc::new(NeverSessionManager::default()),
        config,
    );
    let oauth = oauth::router(state.clone());
    let mcp = Router::new().route(PATH, any(entry)).with_state(McpState {
        app: state,
        service,
    });
    router.merge(mcp).merge(oauth)
}

#[derive(Clone)]
struct McpState {
    app: Arc<AppState>,
    service: StreamableHttpService<OoreMcp, NeverSessionManager>,
}

/// Who is calling, put on the request for the tool handlers.
#[derive(Clone)]
struct Caller {
    session: SessionInfo,
    /// Set by a tool call that needs an ability the token does not have,
    /// when the token came from OAuth and the client can ask for more.
    needs: Arc<OnceLock<Ability>>,
}

/// 404 unless an owner turned MCP on.
async fn require_enabled(pool: &sqlx::SqlitePool) -> Result<(), ApiFailure> {
    let enabled = crate::instance_settings::load_mcp_enabled(pool)
        .await
        .map_err(map_store_error("Failed to check whether MCP is on"))?;
    if enabled {
        Ok(())
    } else {
        Err(not_found("not_found", "Not found"))
    }
}

/// Browsers send `Origin`; agents do not. A page may call the endpoint only
/// from this computer, the public URL or an allowed frontend origin. The
/// request's own `Host` says nothing: with DNS rebinding a hostile page
/// chooses that too.
pub(crate) async fn origin_allowed(state: &AppState, headers: &axum::http::HeaderMap) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return true;
    };
    let Some(origin) = origin
        .to_str()
        .ok()
        .and_then(|origin| url::Url::parse(origin).ok())
    else {
        return false;
    };
    if !matches!(origin.scheme(), "http" | "https") {
        return false;
    }
    if oauth::is_loopback_url(&origin) {
        return true;
    }
    let same = |allowed: &str| {
        url::Url::parse(allowed).is_ok_and(|allowed| allowed.origin() == origin.origin())
    };
    state.public_url.read().await.as_deref().is_some_and(same)
        || state.allowed_origins.read().await.iter().any(|o| same(o))
}

/// A 401 that tells OAuth clients where to sign in and what to ask for
/// (RFC 9728 §5.1, RFC 6750 §3). `invalid` when a token was sent.
fn unauthorized(
    rejection: (StatusCode, axum::Json<oore_contract::ApiError>),
    issuer: Option<&str>,
    invalid: bool,
) -> Response {
    let mut response = rejection.into_response();
    if response.status() == StatusCode::UNAUTHORIZED {
        let mut challenge = "Bearer realm=\"oore\"".to_string();
        if invalid {
            challenge.push_str(", error=\"invalid_token\"");
        }
        if let Some(issuer) = issuer {
            challenge.push_str(&format!(
                ", resource_metadata=\"{}\", scope=\"{}\"",
                oauth::resource_metadata_url(issuer),
                oauth::DEFAULT_SCOPES.join(" ")
            ));
        }
        if let Ok(value) = HeaderValue::from_str(&challenge) {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, value);
        }
    }
    response
}

async fn entry(State(state): State<McpState>, request: Request) -> Response {
    if let Err(error) = require_enabled(&state.app.db).await {
        return error.into_response();
    }
    if !origin_allowed(&state.app, request.headers()).await {
        return forbidden(
            "origin_not_allowed",
            "MCP requests from a browser must come from this Oore instance's public URL or an allowed origin.",
        )
        .into_response();
    }

    let (mut parts, body) = request.into_parts();
    // Resolve the credential here rather than through `AuthUser`: `/mcp`
    // sits outside the API's request-scope layer, and its tool calls go
    // back through that layer, where a token's limits apply.
    let token = extract_bearer(&parts.headers);
    let sent = token.is_some();
    let resolved = match token {
        Some(token) => authenticate_bearer(&state.app, token)
            .await
            .and_then(|session| {
                session.ok_or_else(|| {
                    api_err(
                        StatusCode::UNAUTHORIZED,
                        "invalid_session",
                        "Invalid or expired token",
                    )
                })
            }),
        None => Err(api_err(
            StatusCode::UNAUTHORIZED,
            "missing_auth",
            "Authorization header required",
        )),
    };
    let session = match resolved {
        Ok(session) => session,
        Err(rejection) => {
            let issuer = oauth::issuer(&state.app, &parts.headers).await;
            return unauthorized(rejection, issuer.as_deref(), sent);
        }
    };
    let needs = Arc::new(OnceLock::new());
    let challenge = match &session.token {
        Some(grant) if grant.mcp_only => oauth::issuer(&state.app, &parts.headers)
            .await
            .map(|issuer| (issuer, Arc::clone(grant))),
        _ => None,
    };
    parts.extensions.insert(Caller {
        session,
        needs: Arc::clone(&needs),
    });
    let request = Request::from_parts(parts, body);
    // Answers are plain JSON, so the call is over once there is a response.
    let mut response = match state.service.clone().oneshot(request).await {
        Ok(response) => response.map(Body::new),
        Err(never) => match never {},
    };
    if let (Some(needed), Some((issuer, grant))) = (needs.get(), challenge) {
        insufficient_scope(&mut response, &issuer, &grant, *needed);
    }
    response
}

/// Turns the answer into a 403 that names the scopes to sign in again with
/// (RFC 6750 §3.1): what the token has, and what the call needed.
fn insufficient_scope(response: &mut Response, issuer: &str, grant: &TokenGrant, needed: Ability) {
    let mut scopes: Vec<&str> = grant.abilities.iter().map(|a| a.as_str()).collect();
    scopes.push(needed.as_str());
    let challenge = format!(
        "Bearer realm=\"oore\", error=\"insufficient_scope\", scope=\"{}\", resource_metadata=\"{}\"",
        scopes.join(" "),
        oauth::resource_metadata_url(issuer)
    );
    if let Ok(value) = HeaderValue::from_str(&challenge) {
        *response.status_mut() = StatusCode::FORBIDDEN;
        response
            .headers_mut()
            .insert(header::WWW_AUTHENTICATE, value);
    }
}

#[derive(Clone)]
struct OoreMcp {
    /// The daemon's router, without `/mcp`.
    api: Router,
    /// When each token or person called tools lately.
    calls: Arc<Mutex<HashMap<String, VecDeque<i64>>>>,
}

impl OoreMcp {
    fn admit(&self, session: &SessionInfo) -> bool {
        let key = match &session.token {
            Some(grant) => format!("token:{}", grant.id),
            None => format!("user:{}", session.user_id),
        };
        let mut calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        crate::device_login::admit(&mut calls, key, now_unix(), CALLS_WINDOW_SECS, MAX_CALLS)
    }

    fn parts(context: &RequestContext<RoleServer>) -> Option<&axum::http::request::Parts> {
        context.extensions.get::<axum::http::request::Parts>()
    }

    fn caller(context: &RequestContext<RoleServer>) -> Option<&Caller> {
        Self::parts(context)?.extensions.get::<Caller>()
    }

    fn client(&self, context: &RequestContext<RoleServer>) -> Option<ApiClient> {
        let parts = Self::parts(context)?;
        let connect_info = parts.extensions.get::<ConnectInfo<SocketAddr>>().copied();
        Some(ApiClient::new(
            self.api.clone(),
            &parts.headers,
            connect_info,
        ))
    }
}

/// Whether the caller sees a tool. The API checks every call again; this
/// only keeps tools a caller can never use out of the list.
fn visible(effect: Effect, session: &SessionInfo) -> bool {
    match effect {
        Effect::Read | Effect::Link => true,
        Effect::Build => session.role != "qa_viewer" && session.has_ability(Ability::Build),
        Effect::ReleaseOperate => chosen_ability(session, Ability::ReleaseOperate),
        Effect::ReleaseManage => chosen_ability(session, Ability::ReleaseManage),
    }
}

/// The ability that puts a tool in a caller's list.
fn ability_of(effect: Effect) -> Ability {
    match effect {
        Effect::Read | Effect::Link => Ability::Read,
        Effect::Build => Ability::Build,
        Effect::ReleaseOperate => Ability::ReleaseOperate,
        Effect::ReleaseManage => Ability::ReleaseManage,
    }
}

/// Why a tool that exists is not in the caller's list. An agent that read
/// about it in a guide learns what to ask a person for.
fn not_listed(tool: &str, needed: Ability, session: &SessionInfo) -> ToolError {
    if !Ability::implied_by_role(&session.role).contains(&needed) {
        ToolError::role_not_allowed(tool, &session.role)
    } else {
        ToolError::tool_not_allowed(tool, needed)
    }
}

/// Whether the caller may use `change_data`. Which operations it may change
/// is for the API to say.
fn may_change(session: &SessionInfo) -> bool {
    chosen_ability(session, Ability::Manage) || chosen_ability(session, Ability::ReleaseManage)
}

/// Whether someone gave this token `ability` on purpose. Releasing to real
/// users and reading admin data need that: a sign-in session or a token made
/// before abilities existed never may.
fn chosen_ability(session: &SessionInfo, ability: Ability) -> bool {
    session.role != "qa_viewer"
        && session
            .token
            .as_deref()
            .is_some_and(|grant| grant.abilities_chosen && grant.has_ability(ability))
}

impl ServerHandler for OoreMcp {
    fn get_info(&self) -> ServerConfig {
        let capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .enable_prompts()
            .build();
        ServerConfig::new(capabilities)
            .with_server_info(
                Implementation::new("oore", env!("CARGO_PKG_VERSION"))
                    .with_title("Oore")
                    .with_website_url("https://docs.oore.build/build/automate/mcp"),
            )
            .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, rmcp::ErrorData> {
        let Some(caller) = Self::caller(&context) else {
            return Err(rmcp::ErrorData::internal_error("missing caller", None));
        };
        let session = &caller.session;
        let shared = REGISTRY
            .iter()
            .filter(|entry| visible(entry.meta.effect, session))
            .map(ops::describe);
        let own = data::TOOLS
            .iter()
            .filter(|tool| !data::is_change(tool) || may_change(session))
            .cloned();
        let listed = own.chain(shared).collect();
        Ok(ListToolsResult::with_all_items(listed))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, rmcp::ErrorData> {
        let (Some(caller), Some(api)) = (Self::caller(&context), self.client(&context)) else {
            return Err(rmcp::ErrorData::internal_error("missing caller", None));
        };
        let session = &caller.session;
        let shared = oore_ops::find(&request.name);
        let own = data::tool(&request.name);
        let missing = match (shared, own) {
            (Some(entry), _) => {
                (!visible(entry.meta.effect, session)).then(|| ability_of(entry.meta.effect))
            }
            (None, Some(tool)) => (data::is_change(tool) && !may_change(session))
                .then(|| data::change_ability(request.arguments.as_ref()))
                .flatten(),
            (None, None) => {
                return Err(rmcp::ErrorData::invalid_params(
                    format!("Unknown tool: {}", request.name),
                    None,
                ));
            }
        };
        if !self.admit(session) {
            return Ok(ToolError::rate_limited().into_result().into());
        }
        let arguments = request.arguments.unwrap_or_default();
        let answer = match (missing, shared, own) {
            (Some(needed), ..) => Err(not_listed(&request.name, needed, session)),
            (None, Some(entry), _) => ops::call(entry, &api, arguments, &context.ct).await,
            (None, None, Some(tool)) => {
                let allowed = find::Allowed {
                    tool: &|effect| visible(effect, session),
                    read_admin: chosen_ability(session, Ability::ReadAdmin),
                    role: &session.role,
                    change: may_change(session),
                };
                data::call(tool, &api, &arguments, allowed).await
            }
            (None, None, None) => unreachable!("refused above"),
        };
        let result = match answer {
            Ok(value) => {
                let mut result =
                    CallToolResult::success(vec![ContentBlock::text(value.to_string())]);
                result.structured_content = Some(value);
                result
            }
            Err(error) => {
                // Asking for what the person's role never gets would send
                // them round the consent page for nothing.
                if let Some(needed) = error.needs_ability
                    && Ability::implied_by_role(&session.role).contains(&needed)
                {
                    let _ = caller.needs.set(needed);
                }
                error.into_result()
            }
        };
        Ok(result.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, rmcp::ErrorData> {
        Ok(ListResourcesResult::with_all_items(extras::resources()))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, rmcp::ErrorData> {
        extras::read(&request.uri).map(Into::into).ok_or_else(|| {
            rmcp::ErrorData::resource_not_found(format!("No resource {}", request.uri), None)
        })
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, rmcp::ErrorData> {
        Ok(ListPromptsResult::with_all_items(extras::prompts()))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, rmcp::ErrorData> {
        extras::get(&request.name, request.arguments.as_ref())
            .map(Into::into)
            .map_err(|message| rmcp::ErrorData::invalid_params(message, None))
    }
}

#[cfg(test)]
mod tests;
