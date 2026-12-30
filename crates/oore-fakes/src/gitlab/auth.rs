//! Who is asking, and what their token lets them do.
//!
//! Follows <https://docs.gitlab.com/api/rest/authentication/>,
//! <https://docs.gitlab.com/api/personal_access_tokens/> and
//! <https://docs.gitlab.com/api/oauth2/>.

use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::extract::{Request, State as Held};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::{get, post};
use base64::Engine;
use chrono::NaiveDate;
use serde_json::{Value, json};

use super::http::{
    Call, Reply, done, encode, forbidden, message, no_content, pairs, set, text, unauthorized,
};
use super::state::{State, Window, iso, iso_opt};
use crate::common::{Clock, json};

/// How long an OAuth access token lives: "valid for two hours".
pub(crate) const OAUTH_TOKEN_LIFE_SECS: i64 = 7200;
/// Not documented by GitLab: how long an authorization code may wait to be
/// traded. Ten minutes is the default of the library GitLab uses.
const CODE_LIFE_SECS: i64 = 600;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Personal,
    /// A project access token, held by the project's bot user.
    Project,
    /// A group access token, held by the group's bot user.
    Group,
    Oauth {
        client_id: String,
        refresh_token: String,
        /// A refresh token works once.
        refresh_used: bool,
    },
}

#[derive(Clone, Debug)]
pub(crate) struct Token {
    pub id: u64,
    pub secret: String,
    pub kind: Kind,
    pub user_id: u64,
    pub name: String,
    pub scopes: Vec<String>,
    pub created_at: i64,
    /// The day a personal, project or group token expires, at midnight UTC.
    pub expires_on: Option<NaiveDate>,
    /// The second an OAuth token expires.
    pub expires_at: Option<i64>,
    pub revoked: bool,
    pub last_used_at: Option<i64>,
}

impl Token {
    pub fn expired(&self, clock: &Clock) -> bool {
        self.expires_at.is_some_and(|at| at <= clock.now())
            || self
                .expires_on
                .is_some_and(|day| day <= clock.now_utc().date_naive())
    }

    fn json(&self, clock: &Clock) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "revoked": self.revoked,
            "created_at": iso(self.created_at),
            "description": null,
            "scopes": self.scopes,
            "user_id": self.user_id,
            "last_used_at": iso_opt(self.last_used_at),
            "last_used_ips": [],
            "active": !self.revoked && !self.expired(clock),
            "expires_at": self.expires_on.map(|day| day.to_string()),
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Code {
    pub code: String,
    pub user_id: u64,
    pub redirect_uri: String,
    pub scopes: Vec<String>,
    pub expires_at: i64,
    pub used: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct OauthApp {
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uris: Vec<String>,
    pub scopes: Vec<String>,
    pub codes: Vec<Code>,
}

/// The one who sent a request.
pub(crate) struct Caller {
    /// `None` for a request without a token.
    pub user: Option<u64>,
    pub token_id: Option<u64>,
    scopes: Vec<String>,
}

impl Caller {
    /// Refuses a token that has none of the scopes this request accepts:
    /// `api`, `read_api` for reading, and those in `also`. The body and the
    /// `WWW-Authenticate` header list them, as the documents say.
    pub fn needs_scope(&self, method: &Method, also: &[&str]) -> Result<(), Response> {
        if self.token_id.is_none() {
            return Ok(());
        }
        let reading = matches!(*method, Method::GET | Method::HEAD);
        let mut accepted = vec!["api"];
        if reading {
            accepted.push("read_api");
        }
        accepted.extend(also);
        if self
            .scopes
            .iter()
            .any(|held| accepted.contains(&held.as_str()))
        {
            return Ok(());
        }
        let description =
            "The request requires higher privileges than provided by the access token.";
        let scope = accepted.join(" ");
        let mut refusal = json(
            403,
            json!({
                "error": "insufficient_scope",
                "error_description": description,
                "scope": scope,
            }),
        );
        set(
            &mut refusal,
            "www-authenticate",
            &format!(
                "Bearer realm=\"Protected by OAuth 2.0\", error=\"insufficient_scope\", error_description=\"{description}\", scope=\"{scope}\""
            ),
        );
        Err(refusal)
    }

    /// The signed-in user, or 401 for a request without a token.
    pub fn signed_in(&self) -> Result<u64, Response> {
        self.user.ok_or_else(unauthorized)
    }
}

/// What the handlers hold: the clock and everything the stand-in remembers.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub clock: Clock,
    pub state: Arc<Mutex<State>>,
}

impl Ctx {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Opens the state for a request and finds who sent it. Refuses a token
    /// GitLab does not know, has revoked or has seen expire (401), and one
    /// without a scope this request accepts (403).
    pub fn enter(
        &self,
        call: &Call,
        also: &[&str],
    ) -> Result<(MutexGuard<'_, State>, Caller), Response> {
        let mut state = self.lock();
        let caller = self.who(&mut state, call)?;
        caller.needs_scope(&call.method, also)?;
        Ok((state, caller))
    }

    fn who(&self, state: &mut State, call: &Call) -> Result<Caller, Response> {
        let header = |name: &str| {
            call.headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
        };
        let bearer = crate::common::bearer(&call.headers);
        let in_query = call.text("access_token");
        if bearer.is_some() && in_query.is_some() {
            // "Requests that include the token in both places return 400."
            return Err(message(400, "400 Bad request"));
        }
        let private = header("private-token").or_else(|| call.text("private_token"));
        let oauth_style = bearer.or(in_query);
        let Some(secret) = private.clone().or(oauth_style) else {
            return Ok(Caller {
                user: None,
                token_id: None,
                scopes: Vec::new(),
            });
        };
        let now = self.clock.now();
        let token = state
            .tokens
            .iter_mut()
            .find(|token| token.secret == secret)
            // `PRIVATE-TOKEN` is for personal, project and group tokens.
            .filter(|token| private.is_none() || !matches!(token.kind, Kind::Oauth { .. }))
            .filter(|token| !token.revoked && !token.expired(&self.clock));
        // The documents give this one body for a missing, unknown, expired
        // and revoked token. A real instance may say more for some of them.
        let Some(token) = token else {
            return Err(unauthorized());
        };
        token.last_used_at = Some(now);
        let caller = Caller {
            user: Some(token.user_id),
            token_id: Some(token.id),
            scopes: token.scopes.clone(),
        };
        // Not documented in the API pages: what a blocked user's token gets.
        if state
            .user(token_user(&caller))
            .is_none_or(|user| user.blocked)
        {
            return Err(message(
                403,
                "403 Forbidden - Your account has been blocked.",
            ));
        }
        Ok(caller)
    }
}

fn token_user(caller: &Caller) -> u64 {
    caller.user.unwrap_or_default()
}

pub(crate) fn router(ctx: Ctx) -> Router {
    Router::new()
        .route(
            "/api/v4/personal_access_tokens/self",
            get(token_self).delete(token_revoke_self),
        )
        .route(
            "/api/v4/personal_access_tokens/self/rotate",
            post(token_rotate_self),
        )
        .route("/oauth/authorize", get(oauth_authorize))
        .route("/oauth/token", post(oauth_token))
        .route("/oauth/token/info", get(oauth_token_info))
        .route("/oauth/revoke", post(oauth_revoke))
        .with_state(ctx)
}

/// The token a request came with, when it is a personal, project or group
/// access token.
fn own_token(state: &State, caller: &Caller) -> Result<usize, Response> {
    let id = caller.token_id.ok_or_else(unauthorized)?;
    state
        .tokens
        .iter()
        .position(|token| token.id == id && !matches!(token.kind, Kind::Oauth { .. }))
        // Not documented: what an OAuth token gets here.
        .ok_or_else(unauthorized)
}

/// `GET /personal_access_tokens/self`. Any scope may read its own token.
async fn token_self(Held(ctx): Held<Ctx>, call: Call) -> Response {
    done((|| -> Reply {
        let mut state = ctx.lock();
        let caller = ctx.who(&mut state, &call)?;
        let index = own_token(&state, &caller)?;
        Ok(json(200, state.tokens[index].json(&ctx.clock)))
    })())
}

/// `DELETE /personal_access_tokens/self`: "Any token can use this endpoint."
async fn token_revoke_self(Held(ctx): Held<Ctx>, call: Call) -> Response {
    done((|| -> Reply {
        let mut state = ctx.lock();
        let caller = ctx.who(&mut state, &call)?;
        let index = own_token(&state, &caller)?;
        state.tokens[index].revoked = true;
        Ok(no_content())
    })())
}

/// `POST /personal_access_tokens/self/rotate`: revokes the token and gives
/// a new one that lives a week unless `expires_at` says otherwise.
async fn token_rotate_self(Held(ctx): Held<Ctx>, call: Call) -> Response {
    done((|| -> Reply {
        let mut state = ctx.lock();
        let caller = ctx.who(&mut state, &call)?;
        let index = own_token(&state, &caller)?;
        let old = state.tokens[index].clone();
        if old.kind != Kind::Personal {
            return Err(message(405, "405 Method Not Allowed"));
        }
        if !old
            .scopes
            .iter()
            .any(|scope| scope == "api" || scope == "self_rotate")
        {
            return Err(forbidden());
        }
        let expires_on = match call.text("expires_at") {
            Some(day) => Some(
                NaiveDate::parse_from_str(&day, "%Y-%m-%d")
                    .map_err(|_| super::http::bad_parameter("expires_at is invalid"))?,
            ),
            None => Some(ctx.clock.now_utc().date_naive() + chrono::Days::new(7)),
        };
        state.tokens[index].revoked = true;
        let id = state.next_id();
        let new = Token {
            id,
            secret: format!("stand-in-pat-{id}"),
            expires_on,
            created_at: ctx.clock.now(),
            last_used_at: None,
            ..old
        };
        let mut body = new.json(&ctx.clock);
        body["token"] = json!(new.secret);
        state.tokens.push(new);
        Ok(json(200, body))
    })())
}

fn oauth_error(status: u16, error: &str, description: &str) -> Response {
    json(
        status,
        json!({ "error": error, "error_description": description }),
    )
}

// GitLab's OAuth pages show no error bodies. These are the errors of
// RFC 6749 section 5.2, worded as the library GitLab uses words them.
fn invalid_grant() -> Response {
    oauth_error(
        400,
        "invalid_grant",
        "The provided authorization grant is invalid, expired, revoked, does not match the redirection URI used in the authorization request, or was issued to another client.",
    )
}

fn invalid_client() -> Response {
    oauth_error(
        401,
        "invalid_client",
        "Client authentication failed due to unknown client, no client authentication included, or unsupported authentication method.",
    )
}

/// The application a token request names, by parameters or by an
/// `Authorization: Basic` header, "but not both".
fn client(state: &State, call: &Call) -> Result<usize, Response> {
    let basic = call
        .headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Basic "))
        .and_then(|encoded| {
            base64::engine::general_purpose::STANDARD
                .decode(encoded.trim())
                .ok()
        })
        .and_then(|decoded| String::from_utf8(decoded).ok())
        .and_then(|pair| {
            pair.split_once(':')
                .map(|(id, secret)| (id.to_string(), secret.to_string()))
        });
    if basic.is_some() && call.has("client_secret") {
        return Err(oauth_error(
            400,
            "invalid_request",
            "The request is missing a required parameter, includes an unsupported parameter value, or is otherwise malformed.",
        ));
    }
    let (id, secret) = match basic {
        Some(pair) => pair,
        None => (
            call.text("client_id").unwrap_or_default(),
            call.text("client_secret").unwrap_or_default(),
        ),
    };
    state
        .apps
        .iter()
        .position(|app| app.client_id == id && app.client_secret == secret)
        .ok_or_else(invalid_client)
}

/// Issues an access token and its refresh token.
pub(crate) fn issue(
    state: &mut State,
    client_id: &str,
    user_id: u64,
    scopes: Vec<String>,
    now: i64,
) -> Value {
    let id = state.next_id();
    let life = state.oauth_token_life;
    let token = Token {
        id,
        secret: format!("stand-in-oauth-access-{id}"),
        kind: Kind::Oauth {
            client_id: client_id.to_string(),
            refresh_token: format!("stand-in-oauth-refresh-{id}"),
            refresh_used: false,
        },
        user_id,
        name: "OAuth".to_string(),
        scopes,
        created_at: now,
        expires_on: None,
        expires_at: Some(now + life),
        revoked: false,
        last_used_at: None,
    };
    let body = json!({
        "access_token": token.secret,
        "token_type": "bearer",
        "expires_in": life,
        "refresh_token": format!("stand-in-oauth-refresh-{id}"),
        "scope": token.scopes.join(" "),
        "created_at": now,
    });
    state.tokens.push(token);
    body
}

/// `POST /oauth/token`, for the `authorization_code` and `refresh_token`
/// grants.
async fn oauth_token(Held(ctx): Held<Ctx>, call: Call) -> Response {
    done((|| -> Reply {
        let mut state = ctx.lock();
        let now = ctx.clock.now();
        let app_index = client(&state, &call)?;
        let client_id = state.apps[app_index].client_id.clone();
        match call.text("grant_type").as_deref() {
            Some("authorization_code") => {
                let code = call.text("code").unwrap_or_default();
                let redirect_uri = call.text("redirect_uri").unwrap_or_default();
                let grant = state.apps[app_index]
                    .codes
                    .iter_mut()
                    .find(|grant| grant.code == code)
                    .filter(|grant| !grant.used && grant.expires_at > now)
                    // "The redirect_uri must match the redirect_uri used in
                    // the original authorization request."
                    .filter(|grant| grant.redirect_uri == redirect_uri)
                    .ok_or_else(invalid_grant)?;
                grant.used = true;
                let (user_id, scopes) = (grant.user_id, grant.scopes.clone());
                Ok(json(
                    200,
                    issue(&mut state, &client_id, user_id, scopes, now),
                ))
            }
            Some("refresh_token") => {
                let given = call.text("refresh_token").unwrap_or_default();
                // The documents' example sends `redirect_uri` here too. It
                // is not checked: a refresh has no redirect to match.
                let old = state
                    .tokens
                    .iter_mut()
                    .find(|token| {
                        matches!(&token.kind, Kind::Oauth { client_id: of, refresh_token, refresh_used }
                            if *of == client_id && *refresh_token == given && !refresh_used)
                    })
                    .ok_or_else(invalid_grant)?;
                // "Refresh tokens may be used even after the access_token
                // itself expires", but not after it was revoked.
                if old.revoked {
                    return Err(invalid_grant());
                }
                // "Invalidates the existing access_token and refresh_token."
                old.revoked = true;
                if let Kind::Oauth { refresh_used, .. } = &mut old.kind {
                    *refresh_used = true;
                }
                let (user_id, scopes) = (old.user_id, old.scopes.clone());
                Ok(json(
                    200,
                    issue(&mut state, &client_id, user_id, scopes, now),
                ))
            }
            _ => Err(oauth_error(
                400,
                "unsupported_grant_type",
                "The authorization grant type is not supported by the authorization server.",
            )),
        }
    })())
}

/// `GET /oauth/token/info`.
async fn oauth_token_info(Held(ctx): Held<Ctx>, call: Call) -> Response {
    let state = ctx.lock();
    let secret = crate::common::bearer(&call.headers).or_else(|| call.text("access_token"));
    let token = state.tokens.iter().find(|token| {
        Some(&token.secret) == secret.as_ref() && !token.revoked && !token.expired(&ctx.clock)
    });
    let Some((token, client_id)) = token.and_then(|token| match &token.kind {
        Kind::Oauth { client_id, .. } => Some((token, client_id)),
        _ => None,
    }) else {
        return oauth_error(401, "invalid_token", "The access token is invalid");
    };
    let left = token.expires_at.map(|at| at - ctx.clock.now());
    json(
        200,
        json!({
            "resource_owner_id": token.user_id,
            "scope": token.scopes,
            "expires_in": left,
            "application": { "uid": client_id },
            "created_at": token.created_at,
            "scopes": token.scopes,
            "expires_in_seconds": left,
        }),
    )
}

/// `POST /oauth/revoke`: "returns a 200 response code and an empty JSON hash".
async fn oauth_revoke(Held(ctx): Held<Ctx>, call: Call) -> Response {
    done((|| -> Reply {
        let mut state = ctx.lock();
        let app_index = client(&state, &call)?;
        let client_id = state.apps[app_index].client_id.clone();
        let given = call.text("token").unwrap_or_default();
        for token in &mut state.tokens {
            if let Kind::Oauth {
                client_id: of,
                refresh_token,
                refresh_used,
            } = &mut token.kind
                && *of == client_id
                && (token.secret == given || *refresh_token == given)
            {
                token.revoked = true;
                *refresh_used = true;
            }
        }
        Ok(json(200, json!({})))
    })())
}

/// What the consent page does when `user` approves: checks the request
/// against the application and gives the address the browser goes to next,
/// with the `code` and the `state`. `Err` is what the page shows instead.
pub(crate) fn approve(
    state: &mut State,
    query: &[(String, String)],
    user_id: u64,
    now: i64,
) -> Result<String, String> {
    let param = |name: &str| {
        query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    };
    let client_id = param("client_id").unwrap_or_default();
    let redirect_uri = param("redirect_uri").unwrap_or_default();
    let code_id = state.next_id();
    let app = state
        .apps
        .iter_mut()
        .find(|app| app.client_id == client_id)
        .ok_or("Client authentication failed due to unknown client, no client authentication included, or unsupported authentication method.")?;
    if !app.redirect_uris.contains(&redirect_uri) {
        return Err("The redirect URI included is not valid.".to_string());
    }
    let with = |pairs: &[(&str, &str)]| {
        let joiner = if redirect_uri.contains('?') { '&' } else { '?' };
        let mut pairs: Vec<String> = pairs
            .iter()
            .map(|(name, value)| format!("{name}={}", encode(value)))
            .collect();
        if let Some(state) = param("state") {
            pairs.push(format!("state={}", encode(&state)));
        }
        format!("{redirect_uri}{joiner}{}", pairs.join("&"))
    };
    if param("response_type").as_deref() != Some("code") {
        return Ok(with(&[("error", "unsupported_response_type")]));
    }
    // "A space-separated list of scopes."
    let scopes: Vec<String> = match param("scope") {
        Some(asked) => asked.split_whitespace().map(str::to_string).collect(),
        None => app.scopes.clone(),
    };
    if scopes.is_empty() || scopes.iter().any(|scope| !app.scopes.contains(scope)) {
        return Ok(with(&[
            ("error", "invalid_scope"),
            (
                "error_description",
                "The requested scope is invalid, unknown, or malformed.",
            ),
        ]));
    }
    let code = format!("stand-in-code-{code_id}");
    app.codes.push(Code {
        code: code.clone(),
        user_id,
        redirect_uri: redirect_uri.clone(),
        scopes,
        expires_at: now + CODE_LIFE_SECS,
        used: false,
    });
    Ok(with(&[("code", &code)]))
}

/// `GET /oauth/authorize`. A real GitLab shows a sign-in page and then asks
/// the user to approve. Here the user a test signed in approves at once.
async fn oauth_authorize(Held(ctx): Held<Ctx>, call: Call) -> Response {
    let mut state = ctx.lock();
    let Some(user) = state.browser_user else {
        let mut response = text(302, "text/html", Vec::new());
        let sign_in = format!("{}/users/sign_in", state.url);
        set(&mut response, "location", &sign_in);
        return response;
    };
    match approve(&mut state, &call.query, user, ctx.clock.now()) {
        Ok(next) => {
            let mut response = text(302, "text/html", Vec::new());
            set(&mut response, "location", &next);
            response
        }
        Err(problem) => text(400, "text/html", problem.into_bytes()),
    }
}

/// Counts requests against the instance's limit and answers 429 past it,
/// with the headers of
/// <https://docs.gitlab.com/administration/settings/user_and_ip_rate_limits/#response-headers>.
pub(crate) async fn limit_rate(Held(ctx): Held<Ctx>, request: Request, next: Next) -> Response {
    let now = ctx.clock.now();
    let headers = request.headers();
    let token = headers
        .get("private-token")
        .or_else(|| headers.get("authorization"))
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            pairs(request.uri().query().unwrap_or_default())
                .into_iter()
                .find(|(name, _)| name == "private_token" || name == "access_token")
                .map(|(_, value)| value)
        });
    let counted = {
        let mut state = ctx.lock();
        state.rate_limit.map(|limit| {
            let window = state
                .windows
                .entry(token.clone().unwrap_or_default())
                .or_insert(Window {
                    started: now,
                    seen: 0,
                });
            if now - window.started >= 60 {
                *window = Window {
                    started: now,
                    seen: 0,
                };
            }
            window.seen += 1;
            (limit, *window)
        })
    };
    let Some((limit, window)) = counted else {
        return next.run(request).await;
    };
    let reset = window.started + 60;
    let throttled = window.seen > limit;
    let mut response = if throttled {
        // "A plain-text body, which by default is `Retry later`."
        text(429, "text/plain", b"Retry later\n".to_vec())
    } else {
        next.run(request).await
    };
    let name = if token.is_some() {
        "throttle_authenticated_api"
    } else {
        "throttle_unauthenticated_api"
    };
    set(&mut response, "ratelimit-limit", &limit.to_string());
    set(&mut response, "ratelimit-name", name);
    set(
        &mut response,
        "ratelimit-observed",
        &window.seen.to_string(),
    );
    set(
        &mut response,
        "ratelimit-remaining",
        &limit.saturating_sub(window.seen).to_string(),
    );
    set(&mut response, "ratelimit-reset", &reset.to_string());
    if throttled {
        let reset_time = chrono::DateTime::from_timestamp(reset, 0)
            .unwrap_or_default()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        set(&mut response, "ratelimit-resettime", &reset_time);
        set(
            &mut response,
            "retry-after",
            &(reset - now).max(1).to_string(),
        );
    }
    response
}
