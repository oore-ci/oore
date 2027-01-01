//! What every stand-in shares: a local server, a record of what was asked, a
//! clock a test can move, and faults a test can plant.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::Value;

/// The largest request a stand-in reads: enough for a test's app bundle.
const BODY_LIMIT: usize = 256 * 1024 * 1024;
/// How much of a request's body the record keeps.
const KEPT_BODY: usize = 64 * 1024;

/// The stand-in's clock. Tokens it issues expire by this clock, so a test
/// makes one expire by moving the clock, not by waiting.
#[derive(Clone, Default)]
pub struct Clock(Arc<AtomicI64>);

impl Clock {
    /// Seconds since 1970, with every [`Clock::advance`] added.
    pub fn now(&self) -> i64 {
        chrono::Utc::now().timestamp() + self.0.load(Ordering::Relaxed)
    }

    pub fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp(self.now(), 0).unwrap_or_default()
    }

    pub fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_secs() as i64, Ordering::Relaxed);
    }
}

/// One request a stand-in received.
#[derive(Debug, Clone)]
pub struct Asked {
    pub method: String,
    pub path: String,
    pub query: String,
    /// The `Authorization` header, if any.
    pub authorization: Option<String>,
    /// The start of the body, as text.
    pub body: String,
    pub body_bytes: usize,
    /// What the stand-in answered. `0` where a fault lost the answer.
    pub status: u16,
}

impl Asked {
    /// The body as JSON, or `Null`.
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }
}

/// Every request a stand-in received, oldest first.
#[derive(Clone, Default)]
pub struct Requests(Arc<Mutex<Record>>);

#[derive(Default)]
struct Record {
    answered: Vec<Asked>,
    /// The requests being worked on, by the number they were given.
    open: BTreeSet<u64>,
    last_number: u64,
}

impl Requests {
    pub fn all(&self) -> Vec<Asked> {
        self.settled().answered.clone()
    }

    /// The record with every request in it that has changed something by now. A
    /// test that saw the change asks a moment before the answer is written
    /// down, so this waits for the requests being worked on.
    fn settled(&self) -> MutexGuard<'_, Record> {
        let started = Instant::now();
        let last = self.0.lock().unwrap().last_number;
        loop {
            let record = self.0.lock().unwrap();
            let waiting = record.open.first().is_some_and(|first| *first <= last);
            if !waiting || started.elapsed() > Duration::from_secs(1) {
                return record;
            }
            drop(record);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn begin(&self) -> Open {
        let mut record = self.0.lock().unwrap();
        record.last_number += 1;
        let number = record.last_number;
        record.open.insert(number);
        Open(self.clone(), number)
    }

    fn write_down(&self, asked: Asked) {
        self.0.lock().unwrap().answered.push(asked);
    }

    /// Requests whose method is `method` and whose path matches `path`, where
    /// `*` stands for any run of characters.
    pub fn matching(&self, method: &str, path: &str) -> Vec<Asked> {
        let record = self.settled();
        record
            .answered
            .iter()
            .filter(|asked| asked.method.eq_ignore_ascii_case(method) && glob(path, &asked.path))
            .cloned()
            .collect()
    }

    pub fn count(&self, method: &str, path: &str) -> usize {
        self.matching(method, path).len()
    }

    pub fn clear(&self) {
        self.settled().answered.clear();
    }
}

/// A request being worked on. It ends when this is dropped, also when the
/// caller went away before the answer.
struct Open(Requests, u64);

impl Drop for Open {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().open.remove(&self.1);
    }
}

/// What a planted fault does to a request it matches.
#[derive(Debug, Clone)]
enum Outcome {
    /// The service answers this instead of doing the work.
    Reply {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    /// The service does the work, and the answer never arrives.
    LoseReply,
    /// The service does the work as usual (after any delay).
    Pass,
}

/// Something that goes wrong at a service: a refusal, a slow answer, an
/// answer that is lost on the way.
///
/// ```ignore
/// // Google is overloaded for the next two commits.
/// google.faults.plant(Fault::on("POST", "*/edits/*:commit").reply(503, "{}").times(2));
/// // The upload reaches Apple, but the answer is lost.
/// apple.faults.plant(Fault::on("PATCH", "/v1/builds/*").lose_reply().once());
/// ```
#[derive(Debug, Clone)]
pub struct Fault {
    method: Option<String>,
    path: String,
    left: Option<u32>,
    skip: u32,
    delay: Duration,
    outcome: Outcome,
}

impl Fault {
    /// A fault for requests with this method (`"*"` for any) and a path that
    /// matches `path`, where `*` stands for any run of characters. Until
    /// [`Fault::times`] says otherwise, it applies to every such request.
    pub fn on(method: &str, path: &str) -> Self {
        Self {
            method: (method != "*").then(|| method.to_ascii_uppercase()),
            path: path.to_string(),
            left: None,
            skip: 0,
            delay: Duration::ZERO,
            outcome: Outcome::Pass,
        }
    }

    /// Answers with `status` and `body` instead of doing the work.
    pub fn reply(mut self, status: u16, body: impl Into<String>) -> Self {
        self.outcome = Outcome::Reply {
            status,
            headers: Vec::new(),
            body: body.into(),
        };
        self
    }

    /// Adds a header to the answer of [`Fault::reply`], such as `Retry-After`.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        if let Outcome::Reply { headers, .. } = &mut self.outcome {
            headers.push((name.to_string(), value.to_string()));
        }
        self
    }

    /// Does the work, then cuts the connection before the answer.
    pub fn lose_reply(mut self) -> Self {
        self.outcome = Outcome::LoseReply;
        self
    }

    /// Waits this long before anything else.
    pub fn delay(mut self, by: Duration) -> Self {
        self.delay = by;
        self
    }

    /// Lets the first `count` matching requests through.
    pub fn after(mut self, count: u32) -> Self {
        self.skip = count;
        self
    }

    /// Applies to the next `count` matching requests only.
    pub fn times(mut self, count: u32) -> Self {
        self.left = Some(count);
        self
    }

    pub fn once(self) -> Self {
        self.times(1)
    }
}

/// The faults planted at one stand-in. The first planted fault that matches
/// a request applies to it.
#[derive(Clone, Default)]
pub struct Faults(Arc<Mutex<Vec<Fault>>>);

impl Faults {
    pub fn plant(&self, fault: Fault) {
        self.0.lock().unwrap().push(fault);
    }

    pub fn clear(&self) {
        self.0.lock().unwrap().clear();
    }

    /// Whether every planted fault that applies a limited number of times has
    /// done so. A delay counts from its start, so a test can act during it.
    pub fn used_up(&self) -> bool {
        let faults = self.0.lock().unwrap();
        faults
            .iter()
            .all(|fault| matches!(fault.left, None | Some(0)))
    }

    fn take(&self, method: &Method, path: &str) -> Option<Fault> {
        let mut faults = self.0.lock().unwrap();
        let index = faults.iter().position(|fault| {
            fault.left != Some(0)
                && fault
                    .method
                    .as_deref()
                    .is_none_or(|wanted| wanted == method.as_str())
                && glob(&fault.path, path)
        })?;
        let fault = &mut faults[index];
        if fault.skip > 0 {
            fault.skip -= 1;
            return None;
        }
        if let Some(left) = &mut fault.left {
            *left -= 1;
        }
        Some(fault.clone())
    }
}

/// Whether `text` matches `pattern`, where `*` stands for any run of
/// characters, `/` included.
pub fn glob(pattern: &str, text: &str) -> bool {
    let Some((head, rest)) = pattern.split_once('*') else {
        return pattern == text;
    };
    let Some(mut text) = text.strip_prefix(head) else {
        return false;
    };
    let mut parts: Vec<&str> = rest.split('*').collect();
    let tail = parts.pop().unwrap_or_default();
    for part in parts {
        match text.find(part) {
            Some(at) => text = &text[at + part.len()..],
            None => return false,
        }
    }
    text.ends_with(tail)
}

/// What a stand-in's handlers and its tests both hold.
#[derive(Clone, Default)]
pub struct Shared {
    pub clock: Clock,
    pub faults: Faults,
    pub requests: Requests,
}

async fn observe(State(shared): State<Shared>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let path = parts.uri.path().to_string();
    let body = match axum::body::to_bytes(body, BODY_LIMIT).await {
        Ok(body) => body,
        Err(_) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
    };
    let mut asked = Asked {
        method: parts.method.to_string(),
        path: path.clone(),
        query: parts.uri.query().unwrap_or_default().to_string(),
        authorization: header_text(&parts.headers, "authorization"),
        body: String::from_utf8_lossy(&body[..body.len().min(KEPT_BODY)]).into_owned(),
        body_bytes: body.len(),
        status: 0,
    };
    let fault = shared.faults.take(&parts.method, &path);
    if let Some(fault) = &fault
        && !fault.delay.is_zero()
    {
        tokio::time::sleep(fault.delay).await;
    }
    let outcome = fault.map_or(Outcome::Pass, |fault| fault.outcome);
    let _open = shared.requests.begin();
    let response = match outcome {
        Outcome::Reply {
            status,
            headers,
            body,
        } => planted_reply(status, &headers, body),
        Outcome::Pass => next.run(Request::from_parts(parts, Body::from(body))).await,
        Outcome::LoseReply => {
            next.run(Request::from_parts(parts, Body::from(body))).await;
            shared.requests.write_down(asked);
            return lost_reply();
        }
    };
    asked.status = response.status().as_u16();
    shared.requests.write_down(asked);
    response
}

fn planted_reply(status: u16, headers: &[(String, String)], body: String) -> Response {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers_out = response.headers_mut();
    headers_out.insert("content-type", HeaderValue::from_static("application/json"));
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::try_from(name.as_str()),
            HeaderValue::try_from(value.as_str()),
        ) {
            headers_out.insert(name, value);
        }
    }
    response
}

/// An answer whose body breaks off, so the caller's connection fails after
/// the service has done the work.
fn lost_reply() -> Response {
    let broken = async_broken_body();
    let mut response = Response::new(Body::from_stream(broken));
    response
        .headers_mut()
        .insert("content-length", HeaderValue::from_static("1024"));
    response
}

fn async_broken_body() -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> {
    futures_util::stream::once(async {
        Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "the stand-in lost this answer on purpose",
        ))
    })
}

pub fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

/// The bearer token of a request, without the `Bearer ` in front.
pub fn bearer(headers: &HeaderMap) -> Option<String> {
    let value = header_text(headers, "authorization")?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim().to_string())
}

/// A JSON answer with `status`.
pub fn json(status: u16, body: Value) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, axum::Json(body)).into_response()
}

/// A running stand-in: its address and what a test may do to it.
#[derive(Clone)]
pub struct Served {
    /// `http://127.0.0.1:<port>`, with no slash at the end.
    pub url: String,
    pub shared: Shared,
}

/// Serves `router` on a free loopback port until the process ends. Every
/// request passes the record and the planted faults first.
pub async fn serve(router: Router, shared: Shared) -> Served {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind a loopback port for a stand-in");
    serve_on(listener, router, shared)
}

/// [`serve`] on a listener the caller bound, for a fixed port.
pub fn serve_on(listener: tokio::net::TcpListener, router: Router, shared: Shared) -> Served {
    let url = format!(
        "http://{}",
        listener.local_addr().expect("the stand-in's address")
    );
    let router = router.layer(axum::middleware::from_fn_with_state(
        shared.clone(),
        observe,
    ));
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    Served { url, shared }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_change_a_test_can_see_has_its_request_in_the_record() {
        let changed = Arc::new(tokio::sync::Notify::new());
        let change = changed.clone();
        let handler = move || async move {
            change.notify_one();
            tokio::time::sleep(Duration::from_millis(50)).await;
            StatusCode::CREATED
        };
        let router = Router::new().route("/thing", axum::routing::post(handler));
        let served = serve(router, Shared::default()).await;
        let call = reqwest::Client::new()
            .post(format!("{}/thing", served.url))
            .send();
        let call = tokio::spawn(call);

        changed.notified().await;
        let asked = served.shared.requests.matching("POST", "/thing");
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].status, 201);
        call.await.unwrap().unwrap();
    }

    #[test]
    fn a_star_stands_for_any_run_of_characters() {
        assert!(glob("/v1/apps", "/v1/apps"));
        assert!(glob("/v1/apps/*", "/v1/apps/42/builds"));
        assert!(glob("*/edits/*:commit", "/x/com.app/edits/e1:commit"));
        assert!(glob("*", "/anything"));
        assert!(!glob("/v1/apps", "/v1/apps/42"));
        assert!(!glob("*/edits/*:commit", "/x/com.app/edits/e1:validate"));
        assert!(!glob("/v1/*/builds", "/v2/42/builds"));
    }
}
