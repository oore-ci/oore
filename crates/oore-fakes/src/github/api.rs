//! The REST API: what every request passes first (the headers GitHub asks
//! for, credentials, rate limits), then the endpoints a CI app calls.

use std::collections::{BTreeSet, HashSet};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State as Shared;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use base64::Engine as _;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde_json::{Value, json};

use super::git::{self, Blob, Entry};
use super::render::iso;
use super::{
    ANONYMOUS_RATE_LIMIT, Author, CheckOutput, CheckRun, Comment, INSTALLATION_RATE_LIMIT,
    Permissions, RateWindow, Repo, Selection, State, Status, Token, key, permissions,
};
use crate::common::header_text;
use crate::keys;

const DOCS: &str = "https://docs.github.com/rest";
const RATE_DOCS: &str = "https://docs.github.com/rest/overview/rate-limits-for-the-rest-api";
const SECONDARY_DOCS: &str = "https://docs.github.com/free-pro-team@latest/rest/overview/rate-limits-for-the-rest-api#about-secondary-rate-limits";
/// <https://docs.github.com/en/rest/about-the-rest-api/api-versions>
const API_VERSIONS: [&str; 2] = ["2022-11-28", "2026-03-10"];
/// "The time must be no more than 10 minutes into the future."
const LONGEST_JWT_SECS: i64 = 600;
/// "Installation tokens expire one hour from the time you create them."
const TOKEN_LIFE_SECS: i64 = 3600;
const MEGABYTE: usize = 1024 * 1024;

/// An answer before it goes on the wire.
pub(super) struct Reply {
    status: u16,
    content_type: &'static str,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}

type Answer = Result<Reply, Reply>;

fn reply(status: u16, body: Value) -> Reply {
    Reply {
        status,
        content_type: "application/json; charset=utf-8",
        headers: Vec::new(),
        body: serde_json::to_vec(&body).expect("an answer is JSON"),
    }
}

/// GitHub's error body, as in
/// <https://docs.github.com/en/rest/using-the-rest-api/troubleshooting-the-rest-api>.
fn error(status: u16, message: &str, docs: &str) -> Reply {
    reply(
        status,
        json!({
            "message": message,
            "documentation_url": docs,
            "status": status.to_string(),
        }),
    )
}

/// A 422 for a request whose fields GitHub does not accept. Each error has
/// a `resource`, a `field` and a `code`: `missing_field`, `invalid`,
/// `unprocessable`, or `custom` with a `message`.
fn invalid(docs: &str, errors: Vec<Value>) -> Reply {
    reply(
        422,
        json!({
            "message": "Validation Failed",
            "errors": errors,
            "documentation_url": docs,
            "status": "422",
        }),
    )
}

fn field_error(resource: &str, field: &str, code: &str) -> Value {
    json!({ "resource": resource, "field": field, "code": code })
}

fn custom_error(resource: &str, field: &str, message: &str) -> Value {
    json!({ "resource": resource, "field": field, "code": "custom", "message": message })
}

fn not_found(docs: &str) -> Reply {
    error(404, "Not Found", docs)
}

/// What GitHub answers an app that lacks the permission, or reaches for
/// something only another kind of credential may touch.
fn not_accessible(docs: &str) -> Reply {
    error(403, "Resource not accessible by integration", docs)
}

fn no_commit(reference: &str, docs: &str) -> Reply {
    error(422, &format!("No commit found for SHA: {reference}"), docs)
}

fn percent_decode(text: &str, plus_is_space: bool) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let hex = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match hex {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(if plus_is_space && bytes[at] == b'+' {
                    b' '
                } else {
                    bytes[at]
                });
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// One request.
struct Call<'a> {
    method: &'a Method,
    path: &'a str,
    segments: Vec<String>,
    query: Vec<(String, String)>,
    headers: &'a HeaderMap,
    body: &'a [u8],
}

impl Call<'_> {
    fn param(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(param, _)| param == name)
            .map(|(_, value)| value.as_str())
    }

    fn accepts(&self, media: &str) -> bool {
        header_text(self.headers, "accept").is_some_and(|accept| accept.contains(media))
    }

    /// The body as a JSON object. No body at all is an empty object.
    fn json(&self) -> Result<Value, Reply> {
        if self.body.iter().all(u8::is_ascii_whitespace) {
            return Ok(json!({}));
        }
        match serde_json::from_slice::<Value>(self.body) {
            Ok(body) if body.is_object() => Ok(body),
            Ok(_) => Err(error(400, "Body should be a JSON object", DOCS)),
            Err(_) => Err(error(400, "Problems parsing JSON", DOCS)),
        }
    }
}

/// Whose credentials a request carries.
enum Caller {
    Anonymous,
    /// An app, by a JWT signed with its key.
    App(u64),
    /// An installation, by an access token.
    Installation(Token),
}

/// What a request needs of a repository: any one of these permissions.
#[derive(Clone, Copy)]
enum Access {
    Read(&'static [&'static str]),
    Write(&'static [&'static str]),
}

const CONTENTS: &[&str] = &["contents"];
const CHECKS: &[&str] = &["checks"];
const STATUSES: &[&str] = &["statuses"];
const PULLS: &[&str] = &["pull_requests"];
/// "Every pull request is an issue": either permission lets an app comment.
const COMMENTS: &[&str] = &["issues", "pull_requests"];
const METADATA: &[&str] = &["metadata"];

fn grants(held: &Permissions, access: Access) -> bool {
    let (names, write) = match access {
        Access::Read(names) => (names, false),
        Access::Write(names) => (names, true),
    };
    names
        .iter()
        .any(|name| match held.get(*name).map(String::as_str) {
            Some("write" | "admin") => true,
            Some("read") => !write,
            _ => false,
        })
}

fn timestamp(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|time| time.timestamp())
}

pub(super) async fn handle(
    Shared(state): Shared<Arc<Mutex<State>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let call = Call {
        method: &method,
        path: uri.path(),
        segments: uri
            .path()
            .split('/')
            .filter(|segment| !segment.is_empty())
            .map(|segment| percent_decode(segment, false))
            .collect(),
        query: uri
            .query()
            .unwrap_or_default()
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| {
                let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
                (percent_decode(name, true), percent_decode(value, true))
            })
            .collect(),
        headers: &headers,
        body: &body,
    };
    let mut state = state.lock().unwrap();
    let answer = state.answer(&call);
    let mut response = Response::new(axum::body::Body::from(answer.body));
    *response.status_mut() = StatusCode::from_u16(answer.status).unwrap_or(StatusCode::OK);
    let out = response.headers_mut();
    let mut set = |name: &'static str, value: &str| {
        if let Ok(value) = HeaderValue::try_from(value) {
            out.insert(HeaderName::from_static(name), value);
        }
    };
    if answer.status != 204 && answer.status != 304 {
        set("content-type", answer.content_type);
    }
    // GitHub's clock, which a caller may set its own by.
    set(
        "date",
        &state
            .clock
            .now_utc()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string(),
    );
    set("x-github-request-id", &uuid::Uuid::new_v4().to_string());
    for (name, value) in &answer.headers {
        set(name, value);
    }
    response
}

impl State {
    /// Every request passes here: the headers GitHub asks for, the rate
    /// limits, the credentials, and then the endpoint.
    fn answer(&mut self, call: &Call) -> Reply {
        // <https://docs.github.com/en/rest/using-the-rest-api/getting-started-with-the-rest-api#user-agent>:
        // "Requests with no `User-Agent` header will be rejected", with this
        // text and no JSON.
        if header_text(call.headers, "user-agent").is_none_or(|agent| agent.trim().is_empty()) {
            return Reply {
                status: 403,
                content_type: "text/plain; charset=utf-8",
                headers: Vec::new(),
                body: b"Request forbidden by administrative rules. Please make sure your request has a User-Agent header (https://docs.github.com/en/rest/overview/resources-in-the-rest-api#user-agent-required). Check https://developer.github.com for other possible causes.\n".to_vec(),
            };
        }
        let mut bucket = ("anonymous".to_string(), ANONYMOUS_RATE_LIMIT);
        let mut counts = true;
        let mut answer = match self.admit(call, &mut bucket, &mut counts) {
            Ok(caller) => self.route(call, &caller).unwrap_or_else(|refusal| refusal),
            Err(refusal) => refusal,
        };
        // <https://docs.github.com/en/rest/using-the-rest-api/best-practices-for-using-the-rest-api#use-conditional-requests-if-appropriate>:
        // an unchanged answer is a 304, which does not count against the
        // primary rate limit.
        if call.method == Method::GET && answer.status == 200 {
            let etag = format!("W/\"{}\"", git::sha1_hex(&answer.body));
            let unchanged = header_text(call.headers, "if-none-match")
                .is_some_and(|known| known.split(',').any(|known| known.trim() == etag));
            if unchanged {
                answer.status = 304;
                answer.body.clear();
                counts = false;
            }
            answer.headers.push(("etag", etag));
        }
        let (name, limit) = bucket;
        let mut window = self.window(&name);
        if counts {
            window.used = (window.used + 1).min(limit);
            self.rates.insert(name, window);
        }
        // <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api#checking-the-status-of-your-rate-limit>
        answer.headers.extend([
            ("x-ratelimit-limit", limit.to_string()),
            (
                "x-ratelimit-remaining",
                limit.saturating_sub(window.used).to_string(),
            ),
            ("x-ratelimit-used", window.used.to_string()),
            ("x-ratelimit-reset", window.reset_at.to_string()),
            ("x-ratelimit-resource", "core".to_string()),
        ]);
        answer
    }

    /// The caller's hour of requests. A new one starts when the last is
    /// over.
    fn window(&self, bucket: &str) -> RateWindow {
        let now = self.now();
        self.rates
            .get(bucket)
            .copied()
            .filter(|window| window.reset_at > now)
            .unwrap_or(RateWindow {
                used: 0,
                reset_at: now + 3600,
            })
    }

    /// Who is asking, unless GitHub refuses before it looks at the
    /// endpoint. `bucket` becomes the rate limit the request counts
    /// against; `counts` turns false where it counts against none.
    fn admit(
        &mut self,
        call: &Call,
        bucket: &mut (String, u64),
        counts: &mut bool,
    ) -> Result<Caller, Reply> {
        let now = self.now();
        // The api-versions page promises a 410 for a version GitHub no
        // longer supports. It has retired none yet, so any other value is a
        // version that never was.
        // Not documented: the 400 and its wording for those.
        if let Some(version) = header_text(call.headers, "x-github-api-version")
            && !API_VERSIONS.contains(&version.trim())
        {
            return Err(error(
                400,
                &format!(
                    "Unsupported API version: {}. Supported versions: {}.",
                    version.trim(),
                    API_VERSIONS.join(", ")
                ),
                "https://docs.github.com/rest/about-the-rest-api/api-versions",
            ));
        }
        // <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api#exceeding-the-rate-limit>:
        // "you will receive a 403 or 429 response" for either limit; the
        // secondary one may name the wait in `retry-after`.
        let limited_status = if self.limits_answer_429 { 429 } else { 403 };
        if let Some((until, retry_after)) = self.secondary {
            if until.is_some_and(|until| until <= now) {
                self.secondary = None;
            } else {
                *counts = false;
                let mut refusal = error(
                    limited_status,
                    "You have exceeded a secondary rate limit. Please wait a few minutes before you try again.",
                    SECONDARY_DOCS,
                );
                if let Some(seconds) = retry_after {
                    refusal.headers.push(("retry-after", seconds.to_string()));
                }
                if let Some(seconds) = retry_after
                    && std::mem::take(&mut self.secondary_from_first_refusal)
                {
                    self.secondary = Some((Some(now + seconds as i64), retry_after));
                }
                return Err(refusal);
            }
        }
        // The manifest code is the only credential of a conversion.
        let converting = matches!(
            call.segments.first().map(String::as_str),
            Some("app-manifests")
        );
        let caller = if converting {
            Caller::Anonymous
        } else {
            self.authenticate(call)?
        };
        let whose = match &caller {
            Caller::Anonymous => "the address 127.0.0.1".to_string(),
            Caller::App(id) => {
                // Not documented: the limit of an app's own JWT requests.
                *bucket = (format!("app:{id}"), INSTALLATION_RATE_LIMIT);
                format!("app ID {id}")
            }
            Caller::Installation(token) => {
                let limit = self
                    .installations
                    .get(&token.installation)
                    .map_or(INSTALLATION_RATE_LIMIT, |found| found.rate_limit);
                *bucket = (format!("installation:{}", token.installation), limit);
                format!("installation ID {}", token.installation)
            }
        };
        if self.window(&bucket.0).used >= bucket.1 {
            *counts = false;
            if let Some(seconds) = self.rates_from_first_refusal.remove(&bucket.0)
                && let Some(window) = self.rates.get_mut(&bucket.0)
            {
                window.reset_at = now + seconds;
            }
            return Err(error(
                limited_status,
                &format!("API rate limit exceeded for {whose}."),
                RATE_DOCS,
            ));
        }
        Ok(caller)
    }

    /// Reads the `Authorization` header, as in
    /// <https://docs.github.com/en/rest/authentication/authenticating-to-the-rest-api>:
    /// `Bearer` or `token` with an installation access token, `Bearer` with
    /// an app's JWT.
    fn authenticate(&self, call: &Call) -> Result<Caller, Reply> {
        let bad = || error(401, "Bad credentials", DOCS);
        let Some(header) = header_text(call.headers, "authorization") else {
            return Ok(Caller::Anonymous);
        };
        let (scheme, credential) = header.split_once(' ').ok_or_else(bad)?;
        let credential = credential.trim();
        let bearer = scheme.eq_ignore_ascii_case("bearer");
        if !bearer && !scheme.eq_ignore_ascii_case("token") {
            return Err(bad());
        }
        if credential.starts_with("eyJ") && credential.matches('.').count() == 2 {
            // "you must use `Authorization: Bearer`" for a JWT.
            // Not documented: what `token` with a JWT gets.
            return if bearer {
                self.app_of_jwt(credential).map(Caller::App)
            } else {
                Err(bad())
            };
        }
        // "Using an expired token produces a status code of 401".
        // Not documented: that a token of a deleted installation gets the
        // same answer, and the 403 with this message for a suspended one.
        let token = self.tokens.get(credential).ok_or_else(bad)?;
        if token.expires_at <= self.now() {
            return Err(bad());
        }
        let installation = self
            .installations
            .get(&token.installation)
            .ok_or_else(bad)?;
        if !self.apps.contains_key(&installation.app_id) {
            return Err(bad());
        }
        if installation.suspended_at.is_some() {
            return Err(error(403, "This installation has been suspended", DOCS));
        }
        Ok(Caller::Installation(token.clone()))
    }

    /// Checks an app's JWT as
    /// <https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/generating-a-json-web-token-jwt-for-a-github-app>
    /// describes it: RS256, `iss` the app's ID or client ID, `iat` in the
    /// past, `exp` no more than ten minutes ahead.
    ///
    /// Not documented: the 401 and the wording of each refusal, which are
    /// what GitHub is seen to answer; and that GitHub allows no slack on
    /// `iat`, which is why the page says to set it 60 seconds back.
    fn app_of_jwt(&self, jwt: &str) -> Result<u64, Reply> {
        let refuse = |message: &str| error(401, message, DOCS);
        let undecodable = || refuse("A JSON web token could not be decoded");
        let claims = jwt
            .split('.')
            .nth(1)
            .and_then(|claims| {
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .decode(claims.trim_end_matches('='))
                    .ok()
            })
            .and_then(|claims| serde_json::from_slice::<Value>(&claims).ok())
            .ok_or_else(undecodable)?;
        let issuer = match &claims["iss"] {
            Value::String(issuer) => issuer.clone(),
            Value::Number(issuer) => issuer.to_string(),
            _ => return Err(refuse("'Issuer' claim ('iss') must be an Integer")),
        };
        let app = self
            .apps
            .values()
            .find(|app| app.id.to_string() == issuer || app.client_id == issuer)
            .filter(|app| !app.key_deleted)
            .ok_or_else(undecodable)?;
        let key = DecodingKey::from_rsa_pem(keys::GITHUB_APP_PUBLIC.as_bytes())
            .expect("the stand-in's own key");
        let mut checks = Validation::new(Algorithm::RS256);
        checks.validate_exp = false;
        checks.validate_aud = false;
        checks.required_spec_claims.clear();
        jsonwebtoken::decode::<Value>(jwt, &key, &checks).map_err(|_| undecodable())?;
        let now = self.now();
        let Some(expires_at) = claims["exp"].as_i64().filter(|at| *at > now) else {
            return Err(refuse(
                "'Expiration time' claim ('exp') must be a numeric value representing the future time at which the assertion expires",
            ));
        };
        if expires_at > now + LONGEST_JWT_SECS {
            return Err(refuse(
                "'Expiration time' claim ('exp') is too far in the future",
            ));
        }
        if claims["iat"].as_i64().is_none_or(|at| at > now) {
            return Err(refuse(
                "'Issued at' claim ('iat') must be an Integer representing the time that the assertion was issued",
            ));
        }
        Ok(app.id)
    }

    fn route(&mut self, call: &Call, caller: &Caller) -> Answer {
        let segments: Vec<&str> = call.segments.iter().map(String::as_str).collect();
        match (call.method.as_str(), segments.as_slice()) {
            ("POST", ["app-manifests", code, "conversions"]) => self.convert_manifest(code),
            ("GET", ["app"]) => {
                let app = &self.apps[&self.as_app(caller)?];
                Ok(reply(200, self.app_json(app)))
            }
            ("GET", ["app", "installations"]) => self.list_installations(call, caller),
            ("GET", ["app", "installations", id]) => {
                let app = self.as_app(caller)?;
                let installation = id
                    .parse()
                    .ok()
                    .and_then(|id: u64| self.installations.get(&id))
                    .filter(|installation| installation.app_id == app)
                    .ok_or_else(|| not_found(APPS_DOCS))?;
                Ok(reply(200, self.installation_json(installation)))
            }
            ("POST", ["app", "installations", id, "access_tokens"]) => {
                self.create_token(call, caller, id)
            }
            ("GET", ["installation", "repositories"]) => {
                self.list_installation_repositories(call, caller)
            }
            (method, ["repos", owner, name, rest @ ..]) => {
                self.repo_route(call, caller, method, &format!("{owner}/{name}"), rest)
            }
            _ => Err(not_found(DOCS)),
        }
    }

    fn repo_route(
        &mut self,
        call: &Call,
        caller: &Caller,
        method: &str,
        full_name: &str,
        rest: &[&str],
    ) -> Answer {
        let read = |state: &State, names, docs| {
            state.open_repo(caller, full_name, Access::Read(names), docs)
        };
        match (method, rest) {
            ("GET", []) => {
                let repo = &self.repos[&read(self, METADATA, REPO_DOCS)?];
                let mut body = self.repo_json(repo);
                body["network_count"] = 0.into();
                body["subscribers_count"] = 0.into();
                Ok(reply(200, body))
            }
            ("GET", ["branches"]) => {
                let repo = &self.repos[&read(self, CONTENTS, BRANCH_DOCS)?];
                let branches = repo
                    .branches
                    .iter()
                    .map(|(name, sha)| {
                        json!({
                            "name": name,
                            "commit": { "sha": sha, "url": format!("{}/commits/{sha}", self.repo_api(repo)) },
                            "protected": false,
                        })
                    })
                    .collect();
                let (page, link) = self.paged(call, branches);
                Ok(with_link(reply(200, Value::Array(page)), link))
            }
            ("GET", ["branches", branch @ ..]) if !branch.is_empty() => {
                let repo = &self.repos[&read(self, CONTENTS, BRANCH_DOCS)?];
                self.branch(repo, &branch.join("/"))
            }
            ("GET", ["commits"]) => {
                let repo = &self.repos[&read(self, CONTENTS, COMMIT_DOCS)?];
                self.list_commits(call, repo)
            }
            ("GET", ["commits", reference @ .., "check-runs"]) if !reference.is_empty() => {
                let repo = &self.repos[&read(self, CHECKS, CHECK_DOCS)?];
                self.list_check_runs(call, repo, &reference.join("/"))
            }
            ("GET", ["commits", reference @ .., "status"]) if !reference.is_empty() => {
                let repo = &self.repos[&read(self, STATUSES, STATUS_DOCS)?];
                self.combined_status(repo, &reference.join("/"))
            }
            ("GET", ["commits", reference @ .., "statuses"]) if !reference.is_empty() => {
                let repo = &self.repos[&read(self, STATUSES, STATUS_DOCS)?];
                self.list_statuses(call, repo, &reference.join("/"))
            }
            // "This resource is also available via a legacy route".
            ("GET", ["statuses", reference @ ..]) if !reference.is_empty() => {
                let repo = &self.repos[&read(self, STATUSES, STATUS_DOCS)?];
                self.list_statuses(call, repo, &reference.join("/"))
            }
            ("GET", ["commits", reference @ ..]) if !reference.is_empty() => {
                let repo = &self.repos[&read(self, CONTENTS, COMMIT_DOCS)?];
                self.commit(call, repo, &reference.join("/"))
            }
            ("GET", ["compare", basehead @ ..]) if !basehead.is_empty() => {
                let repo = &self.repos[&read(self, CONTENTS, COMPARE_DOCS)?];
                self.compare(call, repo, &basehead.join("/"))
            }
            ("GET", ["contents", path @ ..]) => {
                let repo = &self.repos[&read(self, CONTENTS, CONTENTS_DOCS)?];
                self.contents(call, repo, &path.join("/"))
            }
            ("GET", ["git", "trees", tree @ ..]) if !tree.is_empty() => {
                let repo = &self.repos[&read(self, CONTENTS, TREE_DOCS)?];
                self.tree(call, repo, &tree.join("/"))
            }
            ("GET", ["pulls"]) => {
                let repo = &self.repos[&read(self, PULLS, PULL_DOCS)?];
                self.list_pulls(call, repo)
            }
            ("GET", ["pulls", number]) => {
                let repo = &self.repos[&read(self, PULLS, PULL_DOCS)?];
                let pull = number
                    .parse()
                    .ok()
                    .and_then(|number: u64| repo.pulls.get(&number))
                    .ok_or_else(|| not_found(PULL_DOCS))?;
                Ok(reply(200, self.pull_json(repo, pull, true)))
            }
            ("GET", ["pulls", number, "files"]) => {
                let repo = &self.repos[&read(self, PULLS, PULL_DOCS)?];
                let pull = number
                    .parse()
                    .ok()
                    .and_then(|number: u64| repo.pulls.get(&number))
                    .ok_or_else(|| not_found(PULL_DOCS))?;
                // "Responses include a maximum of 3000 files."
                let files = self
                    .pull_changes(repo, pull)
                    .iter()
                    .take(3000)
                    .map(|change| self.change_json(repo, &pull.head_sha, change))
                    .collect();
                let (page, link) = self.paged(call, files);
                Ok(with_link(reply(200, Value::Array(page)), link))
            }
            ("GET", ["issues", number, "comments"]) => {
                let repo = &self.repos[&read(self, COMMENTS, COMMENT_DOCS)?];
                self.list_comments(call, repo, number)
            }
            ("POST", ["issues", number, "comments"]) => {
                let repo =
                    self.open_repo(caller, full_name, Access::Write(COMMENTS), COMMENT_DOCS)?;
                self.create_comment(call, caller, &repo, number)
            }
            ("GET", ["issues", "comments", id]) => {
                let repo = &self.repos[&read(self, COMMENTS, COMMENT_DOCS)?];
                let comment = id
                    .parse()
                    .ok()
                    .and_then(|id: u64| repo.comments.get(&id))
                    .ok_or_else(|| not_found(COMMENT_DOCS))?;
                Ok(reply(200, self.comment_json(repo, comment)))
            }
            ("PATCH" | "DELETE", ["issues", "comments", id]) => {
                let repo =
                    self.open_repo(caller, full_name, Access::Write(COMMENTS), COMMENT_DOCS)?;
                self.change_comment(call, caller, &repo, id)
            }
            ("POST", ["statuses", sha]) => {
                let repo =
                    self.open_repo(caller, full_name, Access::Write(STATUSES), STATUS_DOCS)?;
                self.create_status(call, caller, &repo, sha)
            }
            ("POST", ["check-runs"]) => {
                let repo = self.open_repo(caller, full_name, Access::Write(CHECKS), CHECK_DOCS)?;
                self.write_check_run(call, caller, &repo, None)
            }
            ("GET", ["check-runs", id]) => {
                let repo = &self.repos[&read(self, CHECKS, CHECK_DOCS)?];
                let run = id
                    .parse()
                    .ok()
                    .and_then(|id: u64| repo.check_runs.get(&id))
                    .ok_or_else(|| not_found(CHECK_DOCS))?;
                Ok(reply(200, self.check_run_json(repo, run)))
            }
            ("PATCH", ["check-runs", id]) => {
                let repo = self.open_repo(caller, full_name, Access::Write(CHECKS), CHECK_DOCS)?;
                let id = id.parse().map_err(|_| not_found(CHECK_DOCS))?;
                self.write_check_run(call, caller, &repo, Some(id))
            }
            _ => Err(not_found(DOCS)),
        }
    }

    /// The key of the repository, if the caller may use it this way.
    ///
    /// GitHub hides what a caller may not see: a private repository outside
    /// the installation is a 404, like one that does not exist. A missing
    /// permission is a 403 "Resource not accessible by integration"
    /// (<https://docs.github.com/en/rest/using-the-rest-api/troubleshooting-the-rest-api>).
    /// Anyone may read a public repository.
    fn open_repo(
        &self,
        caller: &Caller,
        full_name: &str,
        access: Access,
        docs: &str,
    ) -> Result<String, Reply> {
        let name = key(full_name);
        let repo = self.repos.get(&name).ok_or_else(|| not_found(docs))?;
        let public_read = !repo.private && matches!(access, Access::Read(_));
        let allowed = match caller {
            Caller::Installation(token) => {
                let reached = self
                    .installations
                    .get(&token.installation)
                    .is_some_and(|installation| self.covers(installation, repo))
                    && token
                        .repos
                        .as_ref()
                        .is_none_or(|narrowed| narrowed.contains(&repo.id));
                if !reached && repo.private {
                    return Err(not_found(docs));
                }
                reached && grants(&token.permissions, access)
            }
            // Not documented: what an app's JWT gets where an installation
            // token is needed. A private repository stays hidden.
            Caller::App(_) if repo.private => return Err(not_found(docs)),
            Caller::App(_) => false,
            Caller::Anonymous if repo.private => return Err(not_found(docs)),
            Caller::Anonymous if public_read => true,
            Caller::Anonymous => return Err(error(401, "Requires authentication", docs)),
        };
        if allowed || public_read {
            Ok(name)
        } else {
            Err(not_accessible(docs))
        }
    }

    /// The app a JWT names. `/app` endpoints take nothing else.
    ///
    /// Not documented: the wording, which is what GitHub is seen to answer
    /// an installation token here.
    fn as_app(&self, caller: &Caller) -> Result<u64, Reply> {
        match caller {
            Caller::App(id) => Ok(*id),
            _ => Err(error(401, "A JSON web token could not be decoded", DOCS)),
        }
    }

    /// One page of `items`, and the `Link` header for the others, as in
    /// <https://docs.github.com/en/rest/using-the-rest-api/using-pagination-in-the-rest-api>:
    /// `per_page` (30, at most 100) and `page` (from 1).
    fn paged<T>(&self, call: &Call, items: Vec<T>) -> (Vec<T>, Option<String>) {
        let per_page = call
            .param("per_page")
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|per_page| *per_page > 0)
            .unwrap_or(30)
            .min(100);
        let page = call
            .param("page")
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|page| *page > 0)
            .unwrap_or(1);
        let last = items.len().div_ceil(per_page).max(1);
        let url = |page: usize| {
            let mut query: Vec<String> = call
                .query
                .iter()
                .filter(|(name, _)| name != "page")
                .map(|(name, value)| format!("{name}={}", encode_query(value)))
                .collect();
            query.push(format!("page={page}"));
            format!("<{}{}?{}>", self.api, call.path, query.join("&"))
        };
        let mut links = Vec::new();
        if page > 1 {
            links.push(format!("{}; rel=\"prev\"", url(page - 1)));
        }
        if page < last {
            links.push(format!("{}; rel=\"next\"", url(page + 1)));
            links.push(format!("{}; rel=\"last\"", url(last)));
        }
        if page > 1 {
            links.push(format!("{}; rel=\"first\"", url(1)));
        }
        let items = items
            .into_iter()
            .skip((page - 1).saturating_mul(per_page))
            .take(per_page)
            .collect();
        (items, (!links.is_empty()).then(|| links.join(", ")))
    }
}

fn encode_query(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

fn with_link(mut answer: Reply, link: Option<String>) -> Reply {
    if let Some(link) = link {
        answer.headers.push(("link", link));
    }
    answer
}

/// <https://docs.github.com/en/rest/apps/apps>
const APPS_DOCS: &str = "https://docs.github.com/rest/apps/apps";

impl State {
    /// `POST /app-manifests/{code}/conversions`
    /// (<https://docs.github.com/en/rest/apps/apps#create-a-github-app-from-a-manifest>,
    /// <https://docs.github.com/en/apps/sharing-github-apps/registering-a-github-app-from-a-manifest>):
    /// trades the code for the new app's id, key and secrets. "You must
    /// complete this step of the GitHub App Manifest flow within one hour",
    /// and a code works once.
    fn convert_manifest(&mut self, code: &str) -> Answer {
        let docs = "https://docs.github.com/rest/apps/apps#create-a-github-app-from-a-manifest";
        let pending = self.codes.remove(code).ok_or_else(|| not_found(docs))?;
        if pending.expires_at <= self.now() {
            return Err(not_found(docs));
        }
        let manifest = &pending.manifest;
        let granted: Vec<(&str, &str)> = manifest["default_permissions"]
            .as_object()
            .map(|asked| {
                asked
                    .iter()
                    .filter_map(|(name, level)| Some((name.as_str(), level.as_str()?)))
                    .collect()
            })
            .unwrap_or_default();
        let events = manifest["default_events"]
            .as_array()
            .map(|events| {
                events
                    .iter()
                    .filter_map(|event| event.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        let id = self.add_app(
            manifest["name"].as_str().unwrap_or("stand-in-app"),
            &pending.owner,
            permissions(&granted),
            events,
            manifest["hook_attributes"]["url"]
                .as_str()
                .map(str::to_string),
            manifest["url"].as_str().unwrap_or_default(),
        );
        let app = &self.apps[&id];
        let mut body = self.app_json(app);
        body["client_secret"] = app.client_secret.as_str().into();
        body["webhook_secret"] = app.webhook_secret.clone().into();
        body["pem"] = self.app_handle(id).private_key.into();
        Ok(reply(201, body))
    }

    /// `GET /app/installations`
    /// (<https://docs.github.com/en/rest/apps/apps#list-installations-for-the-authenticated-app>).
    fn list_installations(&self, call: &Call, caller: &Caller) -> Answer {
        let app = self.as_app(caller)?;
        let installations = self
            .installations
            .values()
            .filter(|installation| installation.app_id == app)
            .map(|installation| self.installation_json(installation))
            .collect();
        let (page, link) = self.paged(call, installations);
        Ok(with_link(reply(200, Value::Array(page)), link))
    }

    /// `POST /app/installations/{installation_id}/access_tokens`
    /// (<https://docs.github.com/en/rest/apps/apps#create-an-installation-access-token-for-an-app>):
    /// a token that lives one hour, for all of the installation or for the
    /// `repositories`, `repository_ids` and `permissions` the body names.
    /// "The installation access token cannot be granted access to
    /// repositories that the installation was not granted access to", nor
    /// "permissions that the app was not granted".
    ///
    /// Not documented: the wording of those two refusals, and the 403 for a
    /// suspended installation.
    fn create_token(&mut self, call: &Call, caller: &Caller, id: &str) -> Answer {
        let docs =
            "https://docs.github.com/rest/apps/apps#create-an-installation-access-token-for-an-app";
        let app = self.as_app(caller)?;
        let installation = id
            .parse()
            .ok()
            .and_then(|id: u64| self.installations.get(&id))
            .filter(|installation| installation.app_id == app)
            .cloned()
            .ok_or_else(|| not_found(docs))?;
        if installation.suspended_at.is_some() {
            return Err(error(403, "This installation has been suspended", docs));
        }
        let body = call.json()?;
        let number = self.id();
        let reachable = self.repos_of(&installation);
        let mut narrowed: Option<BTreeSet<u64>> = None;
        let unreachable = || {
            error(
                422,
                "There is at least one repository that does not exist or is not accessible to the parent installation.",
                docs,
            )
        };
        if let Some(names) = body["repositories"].as_array() {
            let chosen = narrowed.get_or_insert_default();
            for name in names {
                let repo = reachable
                    .iter()
                    .find(|repo| {
                        name.as_str()
                            .is_some_and(|name| key(name) == key(&repo.name))
                    })
                    .ok_or_else(unreachable)?;
                chosen.insert(repo.id);
            }
        }
        if let Some(ids) = body["repository_ids"].as_array() {
            let chosen = narrowed.get_or_insert_default();
            for id in ids {
                let repo = reachable
                    .iter()
                    .find(|repo| id.as_u64() == Some(repo.id))
                    .ok_or_else(unreachable)?;
                chosen.insert(repo.id);
            }
        }
        // "Up to 500 repositories can be listed in this manner."
        if narrowed.as_ref().is_some_and(|chosen| chosen.len() > 500) {
            return Err(invalid(
                docs,
                vec![field_error("Installation", "repositories", "invalid")],
            ));
        }
        let mut granted = installation.permissions.clone();
        if let Some(asked) = body["permissions"].as_object() {
            granted = Permissions::new();
            for (name, level) in asked {
                let level = level.as_str().unwrap_or_default();
                let held = installation.permissions.get(name).map(String::as_str);
                let within = matches!(
                    (held, level),
                    (Some("write" | "admin"), "read" | "write") | (Some("read"), "read")
                );
                if !within {
                    return Err(error(
                        422,
                        "The permissions requested are not granted to this installation.",
                        docs,
                    ));
                }
                granted.insert(name.clone(), level.to_string());
            }
        }
        let expires_at = self.now() + TOKEN_LIFE_SECS;
        // Real tokens start with `ghs_`. Nothing may depend on their shape,
        // and this one cannot be taken for a real secret.
        let secret = format!("stand-in-installation-token-{number}");
        let mut answer = json!({
            "token": secret,
            "expires_at": iso(expires_at),
            "permissions": granted,
            "repository_selection": match (&narrowed, &installation.selection) {
                (None, Selection::All) => "all",
                _ => "selected",
            },
        });
        if let Some(chosen) = &narrowed {
            answer["repositories"] = reachable
                .iter()
                .filter(|repo| chosen.contains(&repo.id))
                .map(|repo| self.repo_json(repo))
                .collect();
        }
        self.tokens.insert(
            secret,
            Token {
                installation: installation.id,
                expires_at,
                permissions: granted,
                repos: narrowed,
            },
        );
        Ok(reply(201, answer))
    }

    /// `GET /installation/repositories`
    /// (<https://docs.github.com/en/rest/apps/installations#list-repositories-accessible-to-the-app-installation>).
    fn list_installation_repositories(&self, call: &Call, caller: &Caller) -> Answer {
        let docs = "https://docs.github.com/rest/apps/installations#list-repositories-accessible-to-the-app-installation";
        let token = match caller {
            Caller::Installation(token) => token,
            Caller::Anonymous => return Err(error(401, "Requires authentication", docs)),
            // Not documented: what a JWT gets here.
            Caller::App(_) => return Err(not_accessible(docs)),
        };
        let installation = &self.installations[&token.installation];
        let repos: Vec<Value> = self
            .repos_of(installation)
            .into_iter()
            .filter(|repo| {
                token
                    .repos
                    .as_ref()
                    .is_none_or(|chosen| chosen.contains(&repo.id))
            })
            .map(|repo| {
                let mut body = self.repo_json(repo);
                let write = grants(&token.permissions, Access::Write(CONTENTS));
                body["permissions"] = json!({
                    "admin": false, "maintain": false, "push": write, "triage": false, "pull": true,
                });
                body
            })
            .collect();
        let total = repos.len();
        let (page, link) = self.paged(call, repos);
        let body = json!({
            "total_count": total,
            "repository_selection": match installation.selection {
                Selection::All => "all",
                Selection::Selected(_) => "selected",
            },
            "repositories": page,
        });
        Ok(with_link(reply(200, body), link))
    }
}

/// <https://docs.github.com/en/rest/repos/repos#get-a-repository>
const REPO_DOCS: &str = "https://docs.github.com/rest/repos/repos#get-a-repository";
/// <https://docs.github.com/en/rest/branches/branches>
const BRANCH_DOCS: &str = "https://docs.github.com/rest/branches/branches#get-a-branch";
/// <https://docs.github.com/en/rest/commits/commits>
const COMMIT_DOCS: &str = "https://docs.github.com/rest/commits/commits#get-a-commit";
const COMPARE_DOCS: &str = "https://docs.github.com/rest/commits/commits#compare-two-commits";
/// <https://docs.github.com/en/rest/repos/contents#get-repository-content>
const CONTENTS_DOCS: &str = "https://docs.github.com/rest/repos/contents#get-repository-content";
/// <https://docs.github.com/en/rest/git/trees#get-a-tree>
const TREE_DOCS: &str = "https://docs.github.com/rest/git/trees#get-a-tree";

impl State {
    /// `GET /repos/{owner}/{repo}/branches/{branch}`.
    fn branch(&self, repo: &Repo, name: &str) -> Answer {
        let commit = repo
            .branches
            .get(name)
            .and_then(|sha| repo.commits.get(sha))
            .ok_or_else(|| error(404, "Branch not found", BRANCH_DOCS))?;
        let api = format!("{}/branches/{name}", self.repo_api(repo));
        Ok(reply(
            200,
            json!({
                "name": name,
                "commit": self.commit_json(repo, commit, false),
                "_links": {
                    "self": api,
                    "html": format!("https://github.com/{}/tree/{name}", repo.full_name()),
                },
                "protected": false,
                "protection": {
                    "enabled": false,
                    "required_status_checks": { "enforcement_level": "off", "contexts": [], "checks": [] },
                },
                "protection_url": format!("{api}/protection"),
            }),
        ))
    }

    /// `GET /repos/{owner}/{repo}/commits`
    /// (<https://docs.github.com/en/rest/commits/commits#list-commits>):
    /// the history of `sha` (a SHA or branch; the default branch if absent),
    /// newest first, narrowed by `path`, `since` and `until`.
    fn list_commits(&self, call: &Call, repo: &Repo) -> Answer {
        let docs = "https://docs.github.com/rest/commits/commits#list-commits";
        if repo.commits.is_empty() {
            return Err(error(409, "Git Repository is empty.", docs));
        }
        let start = call.param("sha").unwrap_or(&repo.default_branch);
        let head = repo.resolve(start).ok_or_else(|| not_found(docs))?;
        let mut history: Vec<_> = git::ancestors(&repo.commits, &head.sha)
            .iter()
            .filter_map(|sha| repo.commits.get(sha))
            .collect();
        history.sort_by_key(|commit| std::cmp::Reverse(commit.seq));
        let since = call.param("since").and_then(timestamp);
        let until = call.param("until").and_then(timestamp);
        let path = call.param("path").map(|path| path.trim_matches('/'));
        let empty = git::Tree::new();
        history.retain(|commit| {
            let touches = path.is_none_or(|path| {
                let before = commit
                    .parents
                    .first()
                    .and_then(|parent| repo.commits.get(parent))
                    .map_or(&empty, |parent| &*parent.tree);
                let below = format!("{path}/");
                git::changes(before, &commit.tree).iter().any(|change| {
                    std::iter::once(&change.filename)
                        .chain(&change.previous_filename)
                        .any(|name| name == path || name.starts_with(&below))
                })
            });
            touches
                && since.is_none_or(|since| commit.time >= since)
                && until.is_none_or(|until| commit.time <= until)
        });
        let commits = history
            .into_iter()
            .map(|commit| self.commit_json(repo, commit, false))
            .collect();
        let (page, link) = self.paged(call, commits);
        Ok(with_link(reply(200, Value::Array(page)), link))
    }

    /// `GET /repos/{owner}/{repo}/commits/{ref}`
    /// (<https://docs.github.com/en/rest/commits/commits#get-a-commit>).
    /// The reference lists 404 and 422 for a `ref` that names no commit and
    /// does not say which. GitHub is seen to answer 422 "No commit found for
    /// SHA", so the stand-in does.
    ///
    /// The files of a commit past the first 300 are on further pages at
    /// GitHub. The stand-in gives the first 300 only.
    fn commit(&self, call: &Call, repo: &Repo, reference: &str) -> Answer {
        let commit = repo
            .resolve(reference)
            .ok_or_else(|| no_commit(reference, COMMIT_DOCS))?;
        if call.accepts("application/vnd.github.sha") {
            return Ok(Reply {
                status: 200,
                content_type: "application/vnd.github.sha; charset=utf-8",
                headers: Vec::new(),
                body: commit.sha.clone().into_bytes(),
            });
        }
        let mut body = self.commit_json(repo, commit, true);
        if let Some(files) = body["files"].as_array_mut() {
            files.truncate(300);
        }
        Ok(reply(200, body))
    }

    /// `GET /repos/{owner}/{repo}/compare/{basehead}`
    /// (<https://docs.github.com/en/rest/commits/commits#compare-two-commits>):
    /// `BASE...HEAD`, the commits of HEAD that BASE lacks in the order they
    /// were made, and up to 300 files changed since the two parted. Without
    /// `page` or `per_page` it lists at most 250 commits, ending at the
    /// newest; with one of them the commits come in pages and the files on
    /// the first page only.
    fn compare(&self, call: &Call, repo: &Repo, basehead: &str) -> Answer {
        let (base, head) = basehead
            .split_once("...")
            .ok_or_else(|| not_found(COMPARE_DOCS))?;
        let side = |name: &str| {
            // `USERNAME:BRANCH` names a branch of a fork. The stand-in
            // follows only the repository's own.
            let name = match name.split_once(':') {
                Some((owner, branch)) if key(owner) == key(&repo.owner) => branch,
                Some(_) => return Err(not_found(COMPARE_DOCS)),
                None => name,
            };
            repo.resolve(name).ok_or_else(|| not_found(COMPARE_DOCS))
        };
        let (base_commit, head_commit) = (side(base)?, side(head)?);
        let parted = git::merge_base(&repo.commits, &base_commit.sha, &head_commit.sha)
            .and_then(|sha| repo.commits.get(&sha))
            .ok_or_else(|| {
                error(
                    404,
                    &format!("No common ancestor between {base} and {head}."),
                    COMPARE_DOCS,
                )
            })?;
        let of_base: HashSet<String> = git::ancestors(&repo.commits, &base_commit.sha)
            .into_iter()
            .collect();
        let of_head: HashSet<String> = git::ancestors(&repo.commits, &head_commit.sha)
            .into_iter()
            .collect();
        let mut ahead: Vec<_> = of_head
            .difference(&of_base)
            .filter_map(|sha| repo.commits.get(sha))
            .collect();
        ahead.sort_by_key(|commit| commit.seq);
        let behind = of_base.difference(&of_head).count();
        let total = ahead.len();
        let pages = call.param("page").is_some() || call.param("per_page").is_some();
        let first_page = call.param("page").is_none_or(|page| page == "1");
        let (listed, link) = if pages {
            self.paged(call, ahead)
        } else {
            let skipped = ahead.len().saturating_sub(250);
            (ahead.split_off(skipped), None)
        };
        let files: Vec<Value> = if first_page {
            git::changes(&parted.tree, &head_commit.tree)
                .iter()
                .take(300)
                .map(|change| self.change_json(repo, &head_commit.sha, change))
                .collect()
        } else {
            Vec::new()
        };
        let web = format!("https://github.com/{}/compare", repo.full_name());
        let body = json!({
            "url": format!("{}/compare/{base}...{head}", self.repo_api(repo)),
            "html_url": format!("{web}/{base}...{head}"),
            "permalink_url": format!(
                "{web}/{}:{}...{}:{}",
                repo.owner,
                &base_commit.sha[..7],
                repo.owner,
                &head_commit.sha[..7]
            ),
            "diff_url": format!("{web}/{base}...{head}.diff"),
            "patch_url": format!("{web}/{base}...{head}.patch"),
            "base_commit": self.commit_json(repo, base_commit, false),
            "merge_base_commit": self.commit_json(repo, parted, false),
            "status": match (total, behind) {
                (0, 0) => "identical",
                (_, 0) => "ahead",
                (0, _) => "behind",
                _ => "diverged",
            },
            "ahead_by": total,
            "behind_by": behind,
            "total_commits": total,
            "commits": listed
                .into_iter()
                .map(|commit| self.commit_json(repo, commit, false))
                .collect::<Vec<_>>(),
            "files": files,
        });
        Ok(with_link(reply(200, body), link))
    }

    /// `GET /repos/{owner}/{repo}/contents/{path}`
    /// (<https://docs.github.com/en/rest/repos/contents#get-repository-content>):
    /// a file as base64 in JSON, or its bytes for
    /// `application/vnd.github.raw+json`; a directory as an array of its
    /// entries (at most 1,000); `application/vnd.github.object+json` for
    /// either as one object. A file over 1 MB is given only as `raw` or
    /// `object`, one over 100 MB not at all.
    ///
    /// Not documented: the wording of the 404s and of the 403 for a file
    /// that is too large. The `html` media type is not built: it gets JSON.
    fn contents(&self, call: &Call, repo: &Repo, path: &str) -> Answer {
        let named = call.param("ref").unwrap_or(&repo.default_branch);
        let commit = repo.resolve(named).ok_or_else(|| {
            let message = if repo.commits.is_empty() {
                "This repository is empty.".to_string()
            } else {
                format!("No commit found for the ref {named}")
            };
            error(404, &message, CONTENTS_DOCS)
        })?;
        let tree = &*commit.tree;
        let raw = call.accepts("application/vnd.github.raw")
            || call.accepts("application/vnd.github.v3.raw");
        let object = call.accepts("application/vnd.github.object");
        let api = self.repo_api(repo);
        let web = format!("https://github.com/{}", repo.full_name());
        let describe = |path: &str, kind: &str, sha: &str, size: usize| {
            let name = path.rsplit('/').next().unwrap_or_default();
            let git = if kind == "dir" { "trees" } else { "blobs" };
            let page = if kind == "dir" { "tree" } else { "blob" };
            let this = format!("{api}/contents/{path}?ref={named}");
            let git_url = format!("{api}/git/{git}/{sha}");
            let html_url = format!("{web}/{page}/{named}/{path}");
            json!({
                "type": kind,
                "size": size,
                "name": name,
                "path": path,
                "sha": sha,
                "url": this,
                "git_url": git_url,
                "html_url": html_url,
                "download_url": (kind != "dir").then(|| format!(
                    "https://raw.githubusercontent.com/{}/{named}/{path}",
                    repo.full_name()
                )),
                "_links": { "self": this, "git": git_url, "html": html_url },
            })
        };
        let entry_json = |entry: &Entry| match &entry.blob {
            Some(blob) if blob.mode == git::SYMLINK_MODE => {
                describe(&entry.path, "symlink", &entry.sha, blob.data.len())
            }
            Some(blob) => describe(&entry.path, "file", &entry.sha, blob.data.len()),
            None => describe(&entry.path, "dir", &entry.sha, 0),
        };

        let Some(found) = tree.get(path) else {
            let entries = git::entries(tree, path);
            if entries.is_empty() && !path.is_empty() {
                return Err(not_found(CONTENTS_DOCS));
            }
            // "This API has an upper limit of 1,000 files for a directory."
            let listing: Vec<Value> = entries.iter().take(1000).map(entry_json).collect();
            if !object {
                return Ok(reply(200, Value::Array(listing)));
            }
            let mut body = describe(path, "dir", &git::tree_sha(tree, path), 0);
            body["entries"] = Value::Array(listing);
            return Ok(reply(200, body));
        };
        // "If the content is a symlink and the symlink's target is a normal
        // file in the repository, then the API responds with the content of
        // the file. Otherwise, the API responds with an object describing
        // the symlink itself."
        let (blob, link_target): (&Blob, Option<String>) = if found.mode == git::SYMLINK_MODE {
            let target = String::from_utf8_lossy(&found.data).into_owned();
            let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
            match tree
                .get(&resolve_link(directory, &target))
                .filter(|blob| blob.mode != git::SYMLINK_MODE)
            {
                Some(target) => (target, None),
                None => (found, Some(target)),
            }
        } else {
            (found, None)
        };
        let size = blob.data.len();
        let too_large = |limit: &str| {
            let mut refusal = error(
                403,
                &format!(
                    "This API returns blobs up to {limit} in size. The requested blob is too large to fetch via the API, but you can use the Git Data API to request blobs up to 100 MB in size."
                ),
                CONTENTS_DOCS,
            );
            let mut body: Value = serde_json::from_slice(&refusal.body).expect("made above");
            body["errors"] = json!([field_error("Blob", "data", "too_large")]);
            refusal.body = serde_json::to_vec(&body).expect("an answer is JSON");
            refusal
        };
        if size > 100 * MEGABYTE {
            return Err(too_large("100 MB"));
        }
        if raw {
            return Ok(Reply {
                status: 200,
                content_type: "application/vnd.github.raw+json; charset=utf-8",
                headers: Vec::new(),
                body: blob.data.to_vec(),
            });
        }
        if let Some(target) = link_target {
            let mut body = describe(path, "symlink", &blob.sha, size);
            body["target"] = target.into();
            return Ok(reply(200, body));
        }
        let mut body = describe(path, "file", &blob.sha, size);
        if size > MEGABYTE {
            if !object {
                return Err(too_large("1 MB"));
            }
            body["content"] = "".into();
            body["encoding"] = "none".into();
        } else {
            // Base64 in lines of 60 characters, as the examples show it.
            let encoded = base64::engine::general_purpose::STANDARD.encode(&*blob.data);
            let mut content = String::with_capacity(encoded.len() + encoded.len() / 60 + 1);
            for line in encoded.as_bytes().chunks(60) {
                content.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
                content.push('\n');
            }
            body["content"] = content.into();
            body["encoding"] = "base64".into();
        }
        Ok(reply(200, body))
    }

    /// `GET /repos/{owner}/{repo}/git/trees/{tree_sha}`
    /// (<https://docs.github.com/en/rest/git/trees#get-a-tree>): the tree
    /// named by "the SHA1 value or ref (branch or tag) name", one level
    /// deep, or everything below it when `recursive` has any value. Over
    /// the limit, the list is cut short and `truncated` is true.
    ///
    /// Not documented, but so at GitHub: a commit's SHA names its tree too.
    fn tree(&self, call: &Call, repo: &Repo, named: &str) -> Answer {
        let (tree, directory) = match repo.resolve(named) {
            Some(commit) => (&*commit.tree, String::new()),
            None => repo
                .commits
                .values()
                .find_map(|commit| {
                    Some((&*commit.tree, git::directory_named(&commit.tree, named)?))
                })
                .ok_or_else(|| not_found(TREE_DOCS))?,
        };
        let entries = if call.param("recursive").is_some() {
            git::entries_below(tree, &directory)
        } else {
            git::entries(tree, &directory)
        };
        let prefix = if directory.is_empty() {
            0
        } else {
            directory.len() + 1
        };
        let api = self.repo_api(repo);
        let truncated = entries.len() > self.tree_limit;
        let listing: Vec<Value> = entries
            .iter()
            .take(self.tree_limit)
            .map(|entry| {
                let mut item = json!({
                    "path": &entry.path[prefix..],
                    "mode": entry.mode(),
                    "type": if entry.blob.is_some() { "blob" } else { "tree" },
                    "sha": entry.sha,
                    "url": format!(
                        "{api}/git/{}/{}",
                        if entry.blob.is_some() { "blobs" } else { "trees" },
                        entry.sha
                    ),
                });
                if let Some(blob) = &entry.blob {
                    item["size"] = blob.data.len().into();
                }
                item
            })
            .collect();
        let sha = git::tree_sha(tree, &directory);
        Ok(reply(
            200,
            json!({
                "sha": sha,
                "url": format!("{api}/git/trees/{sha}"),
                "tree": listing,
                "truncated": truncated,
            }),
        ))
    }
}

/// Where a symbolic link in `directory` points, as a path from the root.
fn resolve_link(directory: &str, target: &str) -> String {
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        directory
            .split('/')
            .filter(|part| !part.is_empty())
            .collect()
    };
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

/// <https://docs.github.com/en/rest/pulls/pulls>
const PULL_DOCS: &str = "https://docs.github.com/rest/pulls/pulls";
/// <https://docs.github.com/en/rest/issues/comments>
const COMMENT_DOCS: &str = "https://docs.github.com/rest/issues/comments";
/// <https://docs.github.com/en/rest/commits/statuses>
const STATUS_DOCS: &str = "https://docs.github.com/rest/commits/statuses";
/// <https://docs.github.com/en/rest/checks/runs>
const CHECK_DOCS: &str = "https://docs.github.com/rest/checks/runs";

impl State {
    /// `GET /repos/{owner}/{repo}/pulls`
    /// (<https://docs.github.com/en/rest/pulls/pulls#list-pull-requests>):
    /// open ones unless `state` says otherwise, newest first unless
    /// `direction` is `asc`, narrowed by `head` (`user:branch`) and `base`.
    fn list_pulls(&self, call: &Call, repo: &Repo) -> Answer {
        let state = call.param("state").unwrap_or("open");
        if !["open", "closed", "all"].contains(&state) {
            return Err(invalid(
                PULL_DOCS,
                vec![field_error("PullRequest", "state", "invalid")],
            ));
        }
        let mut pulls: Vec<_> = repo
            .pulls
            .values()
            .filter(|pull| state == "all" || (state == "open") == pull.open)
            .filter(|pull| call.param("base").is_none_or(|base| base == pull.base_ref))
            .filter(|pull| {
                call.param("head").is_none_or(|head| {
                    let owner = self
                        .repos
                        .get(&pull.head_repo)
                        .map(|repo| repo.owner.as_str())
                        .unwrap_or_default();
                    key(head) == key(&format!("{owner}:{}", pull.head_ref))
                })
            })
            .collect();
        if call.param("direction") != Some("asc") {
            pulls.reverse();
        }
        let pulls = pulls
            .into_iter()
            .map(|pull| self.pull_json(repo, pull, false))
            .collect();
        let (page, link) = self.paged(call, pulls);
        Ok(with_link(reply(200, Value::Array(page)), link))
    }

    /// `GET /repos/{owner}/{repo}/issues/{issue_number}/comments`
    /// (<https://docs.github.com/en/rest/issues/comments#list-issue-comments>):
    /// "ordered by ascending ID", and with `since` only those "last updated
    /// after the given time".
    fn list_comments(&self, call: &Call, repo: &Repo, number: &str) -> Answer {
        let number = number
            .parse()
            .ok()
            .filter(|number: &u64| repo.pulls.contains_key(number))
            .ok_or_else(|| not_found(COMMENT_DOCS))?;
        let since = call.param("since").and_then(timestamp);
        let comments = repo
            .comments
            .values()
            .filter(|comment| comment.issue == number)
            // Not documented: whether a comment updated at that very second
            // is listed. Here it is.
            .filter(|comment| since.is_none_or(|since| comment.updated_at >= since))
            .map(|comment| self.comment_json(repo, comment))
            .collect();
        let (page, link) = self.paged(call, comments);
        Ok(with_link(reply(200, Value::Array(page)), link))
    }

    /// The comment text of a request body.
    ///
    /// Not documented: the limit of 65,536 characters and the wording of the
    /// refusals, which are what GitHub is seen to answer.
    fn comment_body(call: &Call) -> Result<String, Reply> {
        let body = call.json()?;
        let text = match &body["body"] {
            Value::String(text) => text.clone(),
            Value::Null => {
                return Err(invalid(
                    COMMENT_DOCS,
                    vec![field_error("IssueComment", "body", "missing_field")],
                ));
            }
            _ => {
                return Err(invalid(
                    COMMENT_DOCS,
                    vec![field_error("IssueComment", "body", "invalid")],
                ));
            }
        };
        if text.trim().is_empty() {
            return Err(invalid(
                COMMENT_DOCS,
                vec![json!({
                    "resource": "IssueComment",
                    "code": "unprocessable",
                    "field": "data",
                    "message": "Body cannot be blank",
                })],
            ));
        }
        if text.chars().count() > 65536 {
            return Err(invalid(
                COMMENT_DOCS,
                vec![custom_error(
                    "IssueComment",
                    "body",
                    "body is too long (maximum is 65536 characters)",
                )],
            ));
        }
        Ok(text)
    }

    /// The app of an installation's token. Only an app writes through the
    /// stand-in.
    fn writer(caller: &Caller, state: &State) -> u64 {
        match caller {
            Caller::Installation(token) => state.installations[&token.installation].app_id,
            _ => unreachable!("only an installation is let through to write"),
        }
    }

    /// `POST /repos/{owner}/{repo}/issues/{issue_number}/comments`
    /// (<https://docs.github.com/en/rest/issues/comments#create-an-issue-comment>).
    fn create_comment(&mut self, call: &Call, caller: &Caller, repo: &str, number: &str) -> Answer {
        let number = number
            .parse()
            .ok()
            .filter(|number: &u64| self.repos[repo].pulls.contains_key(number))
            .ok_or_else(|| not_found(COMMENT_DOCS))?;
        let body = Self::comment_body(call)?;
        let now = self.now();
        let comment = Comment {
            id: self.id(),
            issue: number,
            body,
            author: Author::App(Self::writer(caller, self)),
            created_at: now,
            updated_at: now,
        };
        let repo_mut = self.repos.get_mut(repo).expect("opened above");
        repo_mut.comments.insert(comment.id, comment.clone());
        let repo = &self.repos[repo];
        let body = self.comment_json(repo, &comment);
        let mut answer = reply(201, body);
        answer.headers.push((
            "location",
            format!("{}/issues/comments/{}", self.repo_api(repo), comment.id),
        ));
        Ok(answer)
    }

    /// `PATCH` and `DELETE /repos/{owner}/{repo}/issues/comments/{comment_id}`
    /// (<https://docs.github.com/en/rest/issues/comments#update-an-issue-comment>).
    ///
    /// Not documented: the 403 for a comment someone else wrote. An app may
    /// edit only its own.
    fn change_comment(&mut self, call: &Call, caller: &Caller, repo: &str, id: &str) -> Answer {
        let app = Self::writer(caller, self);
        let now = self.now();
        let comments = &mut self.repos.get_mut(repo).expect("opened above").comments;
        let comment = id
            .parse()
            .ok()
            .and_then(|id: u64| comments.get_mut(&id))
            .ok_or_else(|| not_found(COMMENT_DOCS))?;
        if comment.author != Author::App(app) {
            return Err(not_accessible(COMMENT_DOCS));
        }
        if call.method == Method::DELETE {
            let id = comment.id;
            comments.remove(&id);
            return Ok(Reply {
                status: 204,
                content_type: "",
                headers: Vec::new(),
                body: Vec::new(),
            });
        }
        comment.body = Self::comment_body(call)?;
        comment.updated_at = now;
        let comment = comment.clone();
        Ok(reply(200, self.comment_json(&self.repos[repo], &comment)))
    }

    /// `POST /repos/{owner}/{repo}/statuses/{sha}`
    /// (<https://docs.github.com/en/rest/commits/statuses#create-a-commit-status>):
    /// `state` is `error`, `failure`, `pending` or `success`, and "there is
    /// a limit of 1000 statuses per `sha` and `context` within a
    /// repository".
    ///
    /// Not documented: the 140-character limit of `description`, which
    /// GitHub enforces, the refusal of a SHA with no commit, and the
    /// wording of each.
    fn create_status(&mut self, call: &Call, caller: &Caller, repo: &str, sha: &str) -> Answer {
        let body = call.json()?;
        let app = Self::writer(caller, self);
        let found = &self.repos[repo];
        let sha = found
            .commits
            .get(sha)
            .map(|commit| commit.sha.clone())
            .ok_or_else(|| no_commit(sha, STATUS_DOCS))?;
        let mut errors = Vec::new();
        let state = match body["state"].as_str() {
            Some(state) if ["error", "failure", "pending", "success"].contains(&state) => state,
            Some(_) => {
                errors.push(field_error("Status", "state", "invalid"));
                ""
            }
            None => {
                errors.push(field_error("Status", "state", "missing_field"));
                ""
            }
        };
        let description = body["description"].as_str();
        if description.is_some_and(|text| text.chars().count() > 140) {
            errors.push(custom_error(
                "Status",
                "description",
                "description is too long (maximum is 140 characters)",
            ));
        }
        // "This field is case-insensitive."
        let context = body["context"].as_str().unwrap_or("default");
        let same = found
            .statuses
            .iter()
            .filter(|status| status.sha == sha && key(&status.context) == key(context))
            .count();
        if same >= 1000 {
            errors.push(custom_error(
                "Status",
                "context",
                "This SHA and context has reached the maximum number of statuses.",
            ));
        }
        if !errors.is_empty() {
            return Err(invalid(STATUS_DOCS, errors));
        }
        let status = Status {
            id: self.id(),
            sha,
            state: state.to_string(),
            description: description.map(str::to_string),
            target_url: body["target_url"].as_str().map(str::to_string),
            context: context.to_string(),
            creator: Author::App(app),
            created_at: self.now(),
        };
        self.repos
            .get_mut(repo)
            .expect("opened above")
            .statuses
            .push(status.clone());
        let repo = &self.repos[repo];
        let mut answer = reply(201, self.status_json(repo, &status));
        answer.headers.push((
            "location",
            format!("{}/statuses/{}", self.repo_api(repo), status.sha),
        ));
        Ok(answer)
    }

    /// `GET /repos/{owner}/{repo}/commits/{ref}/statuses`
    /// (<https://docs.github.com/en/rest/commits/statuses#list-commit-statuses-for-a-reference>):
    /// "in reverse chronological order".
    fn list_statuses(&self, call: &Call, repo: &Repo, reference: &str) -> Answer {
        let commit = repo
            .resolve(reference)
            .ok_or_else(|| no_commit(reference, STATUS_DOCS))?;
        let statuses = repo
            .statuses
            .iter()
            .rev()
            .filter(|status| status.sha == commit.sha)
            .map(|status| self.status_json(repo, status))
            .collect();
        let (page, link) = self.paged(call, statuses);
        Ok(with_link(reply(200, Value::Array(page)), link))
    }

    /// `GET /repos/{owner}/{repo}/commits/{ref}/status`
    /// (<https://docs.github.com/en/rest/commits/statuses#get-the-combined-status-for-a-specific-reference>):
    /// the latest status of each context, and `failure` if any of them is
    /// `error` or `failure`, `pending` if there are none or one is
    /// `pending`, else `success`.
    fn combined_status(&self, repo: &Repo, reference: &str) -> Answer {
        let commit = repo
            .resolve(reference)
            .ok_or_else(|| no_commit(reference, STATUS_DOCS))?;
        let mut seen = HashSet::new();
        let latest: Vec<&Status> = repo
            .statuses
            .iter()
            .rev()
            .filter(|status| status.sha == commit.sha && seen.insert(key(&status.context)))
            .collect();
        let state = if latest
            .iter()
            .any(|status| status.state == "error" || status.state == "failure")
        {
            "failure"
        } else if latest.is_empty() || latest.iter().any(|status| status.state == "pending") {
            "pending"
        } else {
            "success"
        };
        let api = self.repo_api(repo);
        Ok(reply(
            200,
            json!({
                "state": state,
                "statuses": latest
                    .iter()
                    .map(|status| {
                        let mut body = self.status_json(repo, status);
                        if let Some(fields) = body.as_object_mut() {
                            fields.remove("creator");
                        }
                        body
                    })
                    .collect::<Vec<_>>(),
                "sha": commit.sha,
                "total_count": latest.len(),
                "repository": self.repo_json(repo),
                "commit_url": format!("{api}/commits/{}", commit.sha),
                "url": format!("{api}/commits/{}/status", commit.sha),
            }),
        ))
    }

    /// `GET /repos/{owner}/{repo}/commits/{ref}/check-runs`
    /// (<https://docs.github.com/en/rest/checks/runs#list-check-runs-for-a-git-reference>):
    /// narrowed by `check_name`, `status` and `app_id`; `filter` is `latest`
    /// (the newest run of each name, the default) or `all`.
    ///
    /// Not documented: the order, here oldest first, and the answer for a
    /// `ref` that names no commit, here the 422 of the commits endpoint.
    fn list_check_runs(&self, call: &Call, repo: &Repo, reference: &str) -> Answer {
        let commit = repo
            .resolve(reference)
            .ok_or_else(|| no_commit(reference, CHECK_DOCS))?;
        let mut runs: Vec<&CheckRun> = repo
            .check_runs
            .values()
            .filter(|run| run.head_sha == commit.sha)
            .filter(|run| call.param("check_name").is_none_or(|name| name == run.name))
            .filter(|run| {
                call.param("status")
                    .is_none_or(|status| status == run.status)
            })
            .filter(|run| {
                call.param("app_id")
                    .is_none_or(|app| app == run.app_id.to_string())
            })
            .collect();
        if call.param("filter") != Some("all") {
            let mut seen = HashSet::new();
            runs.reverse();
            runs.retain(|run| seen.insert((run.app_id, run.name.clone())));
            runs.reverse();
        }
        let total = runs.len();
        let runs = runs
            .into_iter()
            .map(|run| self.check_run_json(repo, run))
            .collect();
        let (page, link) = self.paged(call, runs);
        Ok(with_link(
            reply(200, json!({ "total_count": total, "check_runs": page })),
            link,
        ))
    }

    /// `POST /repos/{owner}/{repo}/check-runs` and
    /// `PATCH /repos/{owner}/{repo}/check-runs/{check_run_id}`
    /// (<https://docs.github.com/en/rest/checks/runs#create-a-check-run>,
    /// `#update-a-check-run`). The rules of the reference:
    ///
    /// - `name` and `head_sha` are required to create a run.
    /// - `status` is `queued`, `in_progress` or `completed`; "only GitHub
    ///   Actions can set a status of `waiting`, `pending`, or `requested`".
    /// - `conclusion` is "required if you provide `completed_at` or a
    ///   `status` of `completed`", sets the status to `completed`, and
    ///   cannot be `stale`.
    /// - `output` needs `title` and `summary`; `summary` and `text` hold at
    ///   most 65535 characters; at most 50 annotations per request, which
    ///   add to those of earlier requests; at most three `actions`.
    /// - GitHub keeps 1000 runs of one name in a check suite and deletes
    ///   older ones.
    ///
    /// Not documented: that only the app that made a run may update it, that
    /// `head_sha` must name a commit of the repository, that a status other
    /// than `completed` clears an earlier conclusion, and that a new run
    /// starts `queued` with `started_at` set to now.
    fn write_check_run(
        &mut self,
        call: &Call,
        caller: &Caller,
        repo: &str,
        existing: Option<u64>,
    ) -> Answer {
        let body = call.json()?;
        let app = Self::writer(caller, self);
        let now = self.now();
        let found = &self.repos[repo];
        let mut errors = Vec::new();
        let mut text = |field: &str, required: bool| -> Option<String> {
            match &body[field] {
                Value::String(text) if !text.is_empty() => Some(text.clone()),
                Value::Null if !required => None,
                Value::Null | Value::String(_) => {
                    errors.push(field_error("CheckRun", field, "missing_field"));
                    None
                }
                _ => {
                    errors.push(field_error("CheckRun", field, "invalid"));
                    None
                }
            }
        };
        let name = text("name", existing.is_none());
        let head_sha = if existing.is_none() {
            text("head_sha", true)
        } else {
            None
        };
        let details_url = text("details_url", false);
        let external_id = text("external_id", false);
        let status = text("status", false);
        let conclusion = text("conclusion", false);
        let mut time = |field: &str| -> Option<i64> {
            let text = body[field].as_str()?;
            let parsed = timestamp(text);
            if parsed.is_none() {
                errors.push(field_error("CheckRun", field, "invalid"));
            }
            parsed
        };
        let started_at = time("started_at");
        let completed_at = time("completed_at");

        let mut run = match existing {
            Some(id) => {
                let run = found
                    .check_runs
                    .get(&id)
                    .ok_or_else(|| not_found(CHECK_DOCS))?;
                if run.app_id != app {
                    return Err(not_accessible(CHECK_DOCS));
                }
                run.clone()
            }
            None => CheckRun {
                id: 0,
                suite: 0,
                app_id: app,
                head_sha: String::new(),
                name: String::new(),
                details_url: None,
                external_id: None,
                status: "queued".to_string(),
                conclusion: None,
                started_at: Some(now),
                completed_at: None,
                output: CheckOutput::default(),
            },
        };
        if let Some(sha) = &head_sha {
            match found.commits.get(sha) {
                Some(commit) => run.head_sha = commit.sha.clone(),
                None => return Err(no_commit(sha, CHECK_DOCS)),
            }
        }
        if let Some(status) = &status {
            if ["queued", "in_progress", "completed"].contains(&status.as_str()) {
                if status != "completed" {
                    run.conclusion = None;
                    run.completed_at = None;
                }
                run.status = status.clone();
            } else {
                errors.push(field_error("CheckRun", "status", "invalid"));
            }
        }
        const CONCLUSIONS: [&str; 7] = [
            "action_required",
            "cancelled",
            "failure",
            "neutral",
            "success",
            "skipped",
            "timed_out",
        ];
        if let Some(conclusion) = conclusion {
            if CONCLUSIONS.contains(&conclusion.as_str()) {
                run.conclusion = Some(conclusion);
                run.status = "completed".to_string();
            } else {
                errors.push(field_error("CheckRun", "conclusion", "invalid"));
            }
        }
        if (run.status == "completed" || completed_at.is_some()) && run.conclusion.is_none() {
            errors.push(field_error("CheckRun", "conclusion", "missing_field"));
        }
        if let Some(output) = body.get("output").filter(|output| !output.is_null()) {
            for field in ["title", "summary"] {
                if output[field].as_str().is_none() {
                    errors.push(field_error(
                        "CheckRun",
                        &format!("output.{field}"),
                        "missing_field",
                    ));
                }
            }
            for field in ["summary", "text"] {
                if output[field]
                    .as_str()
                    .is_some_and(|text| text.chars().count() > 65535)
                {
                    errors.push(field_error(
                        "CheckRun",
                        &format!("output.{field}"),
                        "invalid",
                    ));
                }
            }
            let annotations = output["annotations"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if annotations.len() > 50 {
                errors.push(field_error("CheckRun", "output.annotations", "invalid"));
            }
            for annotation in &annotations {
                for field in [
                    "path",
                    "start_line",
                    "end_line",
                    "annotation_level",
                    "message",
                ] {
                    if annotation[field].is_null() {
                        errors.push(field_error(
                            "CheckRun",
                            &format!("output.annotations.{field}"),
                            "missing_field",
                        ));
                    }
                }
                if annotation["annotation_level"]
                    .as_str()
                    .is_some_and(|level| !["notice", "warning", "failure"].contains(&level))
                {
                    errors.push(field_error(
                        "CheckRun",
                        "output.annotations.annotation_level",
                        "invalid",
                    ));
                }
            }
            run.output.title = output["title"].as_str().map(str::to_string);
            run.output.summary = output["summary"].as_str().map(str::to_string);
            run.output.text = output["text"].as_str().map(str::to_string);
            run.output.annotations.extend(annotations);
        }
        if let Some(actions) = body["actions"].as_array() {
            if actions.len() > 3 {
                errors.push(field_error("CheckRun", "actions", "invalid"));
            }
            for action in actions {
                for (field, longest) in [("label", 20), ("identifier", 20), ("description", 40)] {
                    match action[field].as_str() {
                        None => errors.push(field_error(
                            "CheckRun",
                            &format!("actions.{field}"),
                            "missing_field",
                        )),
                        Some(text) if text.chars().count() > longest => errors.push(field_error(
                            "CheckRun",
                            &format!("actions.{field}"),
                            "invalid",
                        )),
                        Some(_) => {}
                    }
                }
            }
        }
        if !errors.is_empty() {
            return Err(invalid(CHECK_DOCS, errors));
        }
        if let Some(name) = name {
            run.name = name;
        }
        run.details_url = details_url.or(run.details_url);
        run.external_id = external_id.or(run.external_id);
        run.started_at = started_at.or(run.started_at);
        if run.status == "completed" {
            run.completed_at = completed_at.or(run.completed_at).or(Some(now));
        }
        if existing.is_none() {
            run.id = self.id();
            run.suite = self.check_suite(repo, &run.head_sha, app).id;
        }
        let runs = &mut self.repos.get_mut(repo).expect("opened above").check_runs;
        runs.insert(run.id, run.clone());
        let same: Vec<u64> = runs
            .values()
            .filter(|other| other.suite == run.suite && other.name == run.name)
            .map(|other| other.id)
            .collect();
        for old in same.iter().rev().skip(1000) {
            runs.remove(old);
        }
        let status = if existing.is_some() { 200 } else { 201 };
        Ok(reply(status, self.check_run_json(&self.repos[repo], &run)))
    }
}
