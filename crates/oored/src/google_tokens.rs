//! Google access tokens, kept in memory until shortly before they expire.
//!
//! Tokens are never logged or stored. The cache is keyed by the whole service
//! account key, so a caller only gets a token for a key it holds, and a
//! changed key never meets the old one's token.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use oore_google_play::{PlayApiError, TokenRefused};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// Google's tokens live an hour. One with less than this left is replaced, so
/// that a slow run of calls does not outlive its token.
const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);

/// Never keep a token longer than this, whatever Google says.
const MAX_LIFETIME: Duration = Duration::from_secs(60 * 60);

/// The hash of the service account key, and the scope.
type TokenKey = ([u8; 32], &'static str);

/// The last answer to a token request.
enum Answer {
    Token {
        secret: Zeroizing<String>,
        fresh_until: Instant,
    },
    Failed {
        at: Instant,
        message: String,
        refused: Option<TokenRefused>,
    },
}

type Slot = Arc<tokio::sync::Mutex<Option<Answer>>>;

static TOKENS: LazyLock<Mutex<HashMap<TokenKey, Slot>>> = LazyLock::new(Mutex::default);

fn slot(service_account_json: &str, scope: &'static str) -> Slot {
    let key = (Sha256::digest(service_account_json).into(), scope);
    let now = Instant::now();
    let mut tokens = TOKENS.lock().unwrap_or_else(PoisonError::into_inner);
    // Drops what replaced keys and deleted apps left behind.
    tokens.retain(|_, slot| {
        slot.try_lock().map_or(true, |answer| {
            Arc::strong_count(slot) > 1
                || matches!(&*answer, Some(Answer::Token { fresh_until, .. }) if *fresh_until > now)
        })
    });
    tokens.entry(key).or_default().clone()
}

/// A token, and whether it was made for an earlier call. Callers that arrive
/// while one is being made wait for it, and share its failure rather than
/// asking Google again one after the other.
async fn token(
    http: &reqwest::Client,
    service_account_json: &str,
    scope: &'static str,
) -> anyhow::Result<(Zeroizing<String>, bool)> {
    let asked_at = Instant::now();
    let slot = slot(service_account_json, scope);
    let mut slot = slot.lock().await;
    match &*slot {
        Some(Answer::Token {
            secret,
            fresh_until,
        }) if *fresh_until > Instant::now() => return Ok((secret.clone(), true)),
        Some(Answer::Failed {
            at,
            message,
            refused,
        }) if *at >= asked_at => {
            return Err(match refused {
                Some(refused) => refused.clone().into(),
                None => anyhow::anyhow!("{message}"),
            });
        }
        _ => {}
    }
    match oore_google_play::request_access_token(http, service_account_json, scope).await {
        Ok(token) => {
            let secret = Zeroizing::new(token.secret);
            let lifetime = token.expires_in.min(MAX_LIFETIME);
            *slot = Some(Answer::Token {
                secret: secret.clone(),
                fresh_until: Instant::now() + lifetime.saturating_sub(REFRESH_MARGIN),
            });
            Ok((secret, false))
        }
        Err(error) => {
            *slot = Some(Answer::Failed {
                at: Instant::now(),
                message: format!("{error:#}"),
                refused: error.downcast_ref().cloned(),
            });
            Err(error)
        }
    }
}

/// A token for a caller that makes several calls of its own with it, and
/// whether it was made for an earlier call. When Google answers 401 to one of
/// them, the caller must [`forget`] the token, or every later caller gets the
/// same one until it is an hour old.
pub(crate) async fn kept(
    http: &reqwest::Client,
    service_account_json: &str,
    scope: &'static str,
) -> anyhow::Result<(Zeroizing<String>, bool)> {
    token(http, service_account_json, scope).await
}

/// Drops `secret`, unless a newer token already took its place.
pub(crate) async fn forget(service_account_json: &str, scope: &'static str, secret: &str) {
    let slot = slot(service_account_json, scope);
    let mut slot = slot.lock().await;
    if matches!(&*slot, Some(Answer::Token { secret: kept, .. }) if kept.as_str() == secret) {
        *slot = None;
    }
}

/// Runs `call` with a token for the service account. When Google answers 401
/// to a token made for an earlier call, drops it and runs `call` once more
/// with a new one, so `call` must be safe to run twice.
pub(crate) async fn with_token<T, F: Future<Output = anyhow::Result<T>>>(
    http: &reqwest::Client,
    service_account_json: &str,
    scope: &'static str,
    call: impl Fn(Zeroizing<String>) -> F,
) -> anyhow::Result<T> {
    let mut retried = false;
    loop {
        let (secret, reused) = token(http, service_account_json, scope).await?;
        let result = call(secret.clone()).await;
        let turned_down = result.as_ref().is_err_and(|error| {
            error
                .downcast_ref::<PlayApiError>()
                .is_some_and(|error| error.status == reqwest::StatusCode::UNAUTHORIZED)
        });
        if !turned_down {
            return result;
        }
        forget(service_account_json, scope, &secret).await;
        if !reused || retried {
            return result;
        }
        retried = true;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Mutex;

    use axum::extract::{Request, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::{Json, Router};
    use serde_json::json;

    /// Google's token endpoint and Play's edits of one track. A new edit
    /// takes the place of the package's open one, as it does on Google Play.
    #[derive(Default)]
    pub(crate) struct Google {
        /// Tokens handed out, and the ones still good.
        pub(crate) minted: Mutex<Vec<String>>,
        good: Mutex<Vec<String>>,
        /// Method and path of every Play call.
        pub(crate) calls: Mutex<Vec<String>>,
        open: Mutex<std::collections::HashMap<String, String>>,
        /// Answers every Play call with a 429 that asks for a minute.
        pub(crate) limited: std::sync::atomic::AtomicBool,
    }

    impl Google {
        pub(crate) async fn start() -> (std::sync::Arc<Self>, String) {
            let google = std::sync::Arc::new(Self::default());
            let app = Router::new()
                .fallback(answer)
                .with_state(std::sync::Arc::clone(&google));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (google, base)
        }

        pub(crate) fn revoke_tokens(&self) {
            self.good.lock().unwrap().clear();
        }

        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    async fn answer(
        State(google): State<std::sync::Arc<Google>>,
        request: Request,
    ) -> axum::response::Response {
        let path = request.uri().path().to_string();
        if path == "/token" {
            let token = {
                let mut minted = google.minted.lock().unwrap();
                let token = format!("token-{}", minted.len() + 1);
                minted.push(token.clone());
                token
            };
            google.good.lock().unwrap().push(token.clone());
            return Json(json!({ "access_token": token, "expires_in": 3600 })).into_response();
        }
        let call = format!("{} {path}", request.method());
        google.calls.lock().unwrap().push(call.clone());
        if google.limited.load(std::sync::atomic::Ordering::SeqCst) {
            return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "60")], "{}").into_response();
        }
        let token =
            request.headers()["authorization"].to_str().unwrap()["Bearer ".len()..].to_string();
        if !google.good.lock().unwrap().contains(&token) {
            return (StatusCode::UNAUTHORIZED, "{}").into_response();
        }
        let package = path.split('/').nth(1).unwrap().to_string();
        let mut open = google.open.lock().unwrap();
        if path.ends_with("/edits") {
            let edit = format!("e{}", google.calls.lock().unwrap().len());
            open.insert(package, edit.clone());
            return Json(json!({ "id": edit })).into_response();
        }
        if open.get(&package).map(String::as_str) != path.split('/').nth(3) {
            return (StatusCode::BAD_REQUEST, "{}").into_response();
        }
        if call.starts_with("DELETE") {
            open.remove(&package);
        }
        Json(json!({ "tracks": [] })).into_response()
    }

    /// A service account key whose tokens come from `base`.
    pub(crate) fn service_account(base: &str, email: &str) -> String {
        oore_google_play::trust_token_uri_for_tests(&format!("{base}/token"));
        json!({
            "client_email": email,
            "private_key": TEST_RSA_KEY,
            "token_uri": format!("{base}/token"),
        })
        .to_string()
    }

    /// Made for these tests; it opens nothing.
    const TEST_RSA_KEY: &str = "-----BEGIN RSA PRIVATE KEY-----
MIIEpAIBAAKCAQEAtrkQFZMANe/dWcke7va4ixNITQWci/gBNGAsIVmmvHaJdjLn
m7miUgtvwkAXSkYIf5JaTTeKnHOz2HZp6jdSJCN4rm53+lL0Rf7v8wxNFq8oxcrG
rd6Xd4bmnrXVCsVNrqq6AnD0+5XdFUR9xb6X6BXxRmIDbY/2OVYFPVBmBc/BUbKR
M3jngWWXNtZHDTBRytDlj9YeL8Gjz/fNLca0MPjkuXJvpQs5lhVW5IaxofriEmzQ
YgIW9f2xFB1cFjt5OZD2AXCrRhea1xrOZ38+qRXr5evsv2y/RFX26le1oRDXewoC
M23SOzjlx1fENHzLPoIv8gTMMaEHhy/FG4rmXwIDAQABAoIBABPXhiRG8Zo/JohI
y2/OTD09+3dHCWLhrC/Qfw+iuUp0jM97Dk+IxFRTIvBdyVRVb+LP37fMNORxuVvj
hUjbzQhY7xKcswafL3YnuE1qToy3ZJ67OwFHz1GOzUhQHTGtj0FND3noY5IBCiBJ
xGakIGwhcIaLai027tlMZVvtI8cJmL+Z6J4jihwABZkQxH67+M9s3tz1yteA+8Fd
ETUnrqSmyGqaUdfRd73djgfsOOLTxMqPqaV2ZMAkcCZ2NnWLql93iEhTrf5QMUIw
X4MlhS4Zqg13CvU/IUXzDXjOOsqhzvt0oX9g6T12XOrym886RWzYpV+ir1/k9KX5
yYX6zYECgYEA433irSixmpUwUpOM4IrbHlK22fu8su9G0kHyZ+H3bA+fil2znzhf
8PuCrkLX/UevuQHoXltdPpOrQZybcO5T9S9Zl+XrcQQkfuo8ncSvUH0KYEsyJfKR
pfowvgRNewMwtHTGT1Ra1OHxg8Cp1cQBVLxbApo3tpRX2SnH8tyJYqECgYEAzZ71
LHzgLyFq8+C2rMSl8DkvtsNLeZgQzNFnH25DQy2Zod5eatve+qQF2C5lOIYPUSAW
v2Wh3Sk6Ut9t4pRLkYxwHcVVRwo142lkU/QkvYcYdzpIFxQ+ssE/pX2pBf6qk5hT
Ay8uTlgR8GEzpc5XkD+BrKxhhB+KS3HSaXr4qP8CgYBOZZ6NX/28sPcjLfgZlaCn
lYewHWHNJEp6wQFBrYyvr76iV2JEV5AwouxJE34NqfuzvSWQBtpea1NUXBzxUSCb
2UJ951046F2PYzeagyKLkVvXDXLtwudQlKThhugQoWvSdH+27PIUdPzfE7EzmsV+
px6SCgVzJTIVA6IFXtz1oQKBgQC3htywY5k5l+s9V+HUnQS7QF+dEf0Iv7inB3Sy
shjpGgdZWgAOAseoEMSCqw5/f/Cl6S1EkjMCEm1TUMdkiBZXB/F+MQanjK6ClywM
Xwp3+9/TczqrFs/Lfv8O9/ToO+EGMdxOKEt9c9A3LJsLr/up7XURqR607e3i3un+
adsOAwKBgQDgOWQvP2px/4IdjqqoddnVBu4Bv6+607x2ko8myGHeHJMkoc1UILb8
jbLTyG13FmGhD6tzFYSGaTI8FrvjUAB6021uIlgUIy6Zk/VYw7FQkyb2t4pes47m
JTGiBBWvMh7bGdouVUGkiasvciajmilrMtENmUD1Yp1MThzUSYx4Bw==
-----END RSA PRIVATE KEY-----
";

    #[tokio::test]
    async fn a_token_is_kept_per_key_and_scope() {
        let (google, base) = Google::start().await;
        let http = reqwest::Client::new();
        let old = service_account(&base, "kept@example.com");
        let new = service_account(&base, "changed@example.com");
        let ask = async |key: &str, scope| {
            super::with_token(&http, key, scope, async |token| Ok(token.to_string()))
                .await
                .unwrap()
        };
        assert_eq!(ask(&old, "play").await, "token-1");
        assert_eq!(ask(&old, "play").await, "token-1");
        assert_eq!(ask(&old, "reporting").await, "token-2");
        assert_eq!(ask(&new, "play").await, "token-3");
        assert_eq!(google.minted.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn callers_at_once_share_one_token_request() {
        let (google, base) = Google::start().await;
        let http = reqwest::Client::new();
        let key = service_account(&base, "shared@example.com");
        let ask = || super::with_token(&http, &key, "play", async |token| Ok(token.to_string()));
        let (a, b, c) = tokio::join!(ask(), ask(), ask());
        assert_eq!([a.unwrap(), b.unwrap(), c.unwrap()], ["token-1"; 3]);
        assert_eq!(google.minted.lock().unwrap().len(), 1);
    }
}
