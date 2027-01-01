//! OAuth 2.0 for service accounts, as in
//! <https://developers.google.com/identity/protocols/oauth2/service-account#httprest>:
//! the caller signs a JWT with the account's key and trades it at `/token`
//! for an access token that lives one hour.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::post;
use axum::{Form, Router};
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::json;

use crate::common::{Clock, bearer, json};
use crate::keys;

const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";
/// The audiences Google accepts, besides this stand-in's own address.
const REAL_AUDIENCES: [&str; 2] = [
    "https://oauth2.googleapis.com/token",
    "https://www.googleapis.com/oauth2/v4/token",
];
/// Google refuses an assertion that claims to live longer than an hour.
const LONGEST_ASSERTION_SECS: i64 = 3600;
const TOKEN_LIFE_SECS: i64 = 3599;
pub const CLOUD_PLATFORM_SCOPE: &str = "https://www.googleapis.com/auth/cloud-platform";

/// Who a request's access token belongs to.
#[derive(Debug, Clone)]
pub struct Caller {
    /// The service account's `client_email`.
    pub email: String,
    pub scopes: Vec<String>,
}

#[derive(Debug, Clone)]
struct Account {
    key_id: String,
    /// A deleted key: Google no longer knows its signature.
    key_deleted: bool,
    /// A disabled account: Google refuses to issue tokens for it.
    disabled: bool,
}

#[derive(Debug, Clone)]
struct Token {
    caller: Caller,
    expires_at: i64,
}

#[derive(Default)]
struct Inner {
    accounts: HashMap<String, Account>,
    tokens: HashMap<String, Token>,
    issued: u64,
}

/// The service accounts Google knows, and the access tokens it issued.
#[derive(Clone)]
pub struct Accounts {
    clock: Clock,
    inner: Arc<Mutex<Inner>>,
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    #[serde(default)]
    scope: String,
    aud: String,
    exp: i64,
    iat: i64,
}

#[derive(Deserialize)]
struct TokenRequest {
    #[serde(default)]
    grant_type: String,
    #[serde(default)]
    assertion: String,
}

fn refused(error: &str, description: &str) -> Response {
    json(
        400,
        json!({ "error": error, "error_description": description }),
    )
}

impl Accounts {
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            inner: Arc::default(),
        }
    }

    pub fn router(&self) -> Router {
        Router::new()
            .route("/token", post(token))
            .with_state(self.clone())
    }

    /// Adds a service account and returns its JSON key file.
    pub fn create(&self, email: &str, token_uri: &str) -> String {
        let mut inner = self.inner.lock().unwrap();
        let key_id = format!("{:040x}", inner.accounts.len() + 1);
        inner.accounts.insert(
            email.to_string(),
            Account {
                key_id: key_id.clone(),
                key_deleted: false,
                disabled: false,
            },
        );
        let project = email
            .split_once('@')
            .and_then(|(_, host)| host.split('.').next())
            .unwrap_or("stand-in");
        json!({
            "type": "service_account",
            "project_id": project,
            "private_key_id": key_id,
            "private_key": keys::GOOGLE_SERVICE_ACCOUNT_PRIVATE,
            "client_email": email,
            "client_id": "100000000000000000001",
            "auth_uri": "https://accounts.google.com/o/oauth2/auth",
            "token_uri": token_uri,
            "auth_provider_x509_cert_url": "https://www.googleapis.com/oauth2/v1/certs",
            "client_x509_cert_url": format!("https://www.googleapis.com/robot/v1/metadata/x509/{email}"),
            "universe_domain": "googleapis.com",
        })
        .to_string()
    }

    /// Deletes the account's key, as in the Cloud console: assertions signed
    /// with it are refused from now on. Tokens already issued live on.
    pub fn delete_key(&self, email: &str) {
        if let Some(account) = self.inner.lock().unwrap().accounts.get_mut(email) {
            account.key_deleted = true;
        }
    }

    /// Disables the account: no new tokens, and its tokens stop working.
    pub fn disable(&self, email: &str) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(account) = inner.accounts.get_mut(email) {
            account.disabled = true;
        }
        inner.tokens.retain(|_, token| token.caller.email != email);
    }

    /// Forgets every access token, as if each had expired.
    pub fn expire_tokens(&self) {
        self.inner.lock().unwrap().tokens.clear();
    }

    /// How many access tokens were issued so far.
    pub fn tokens_issued(&self) -> u64 {
        self.inner.lock().unwrap().issued
    }

    /// The caller of a request that carries a live access token with one of
    /// `scopes`. Otherwise the refusal Google sends: 401 without a live
    /// token, 403 where the token lacks the scope.
    pub fn authorize(&self, headers: &HeaderMap, scopes: &[&str]) -> Result<Caller, Response> {
        let now = self.clock.now();
        let inner = self.inner.lock().unwrap();
        let token = bearer(headers)
            .and_then(|token| inner.tokens.get(&token).cloned())
            .filter(|token| token.expires_at > now);
        let Some(token) = token else {
            return Err(json(
                401,
                json!({ "error": {
                    "code": 401,
                    "message": "Request had invalid authentication credentials. Expected OAuth 2 access token, login cookie or other valid authentication credential. See https://developers.google.com/identity/sign-in/web/devconsole-project.",
                    "status": "UNAUTHENTICATED",
                }}),
            ));
        };
        let allowed = token
            .caller
            .scopes
            .iter()
            .any(|held| scopes.contains(&held.as_str()));
        if !allowed {
            return Err(json(
                403,
                json!({ "error": {
                    "code": 403,
                    "message": "Request had insufficient authentication scopes.",
                    "status": "PERMISSION_DENIED",
                    "details": [{
                        "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                        "reason": "ACCESS_TOKEN_SCOPE_INSUFFICIENT",
                        "domain": "googleapis.com",
                    }],
                }}),
            ));
        }
        Ok(token.caller)
    }
}

async fn token(State(accounts): State<Accounts>, Form(request): Form<TokenRequest>) -> Response {
    if request.grant_type != GRANT_TYPE {
        return refused(
            "unsupported_grant_type",
            &format!("Invalid grant_type: {}", request.grant_type),
        );
    }
    // The signature is checked only once the issuer names a known account.
    let Ok(claimed) = jsonwebtoken::dangerous::insecure_decode::<Claims>(&request.assertion) else {
        return refused("invalid_grant", "Invalid JWT: Token could not be parsed.");
    };
    let key = DecodingKey::from_rsa_pem(keys::GOOGLE_SERVICE_ACCOUNT_PUBLIC.as_bytes())
        .expect("the stand-in's own key");
    let claims = claimed.claims;
    let now = accounts.clock.now();
    let mut inner = accounts.inner.lock().unwrap();
    let Some(account) = inner.accounts.get(&claims.iss).cloned() else {
        return refused("invalid_grant", "Invalid grant: account not found");
    };
    if account.disabled {
        return refused(
            "invalid_grant",
            "Invalid grant: account not found or disabled",
        );
    }
    let mut verified = Validation::new(Algorithm::RS256);
    verified.validate_exp = false;
    verified.validate_aud = false;
    let signed = jsonwebtoken::decode::<Claims>(&request.assertion, &key, &verified).is_ok();
    let key_known = claimed
        .header
        .kid
        .as_deref()
        .is_none_or(|kid| kid == account.key_id);
    if !signed || !key_known || account.key_deleted {
        return refused("invalid_grant", "Invalid JWT Signature.");
    }
    let lifetime_ok = claims.exp > now - 300
        && claims.iat < now + 300
        && claims.exp - claims.iat <= LONGEST_ASSERTION_SECS;
    if !lifetime_ok {
        return refused(
            "invalid_grant",
            "Invalid JWT: Token must be a short-lived token (60 minutes) and in a reasonable timeframe. Check your iat and exp values in the JWT claim.",
        );
    }
    let audience_ok = REAL_AUDIENCES.contains(&claims.aud.as_str())
        || (claims.aud.starts_with("http://127.0.0.1:") && claims.aud.ends_with("/token"));
    if !audience_ok {
        return refused(
            "invalid_grant",
            "Invalid JWT: Failed audience check. The right audience is https://oauth2.googleapis.com/token",
        );
    }
    let scopes: Vec<String> = claims
        .scope
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if scopes.is_empty() {
        return refused(
            "invalid_scope",
            "Invalid OAuth scope or ID token audience provided.",
        );
    }
    inner.issued += 1;
    let access_token = format!("ya29.stand-in.{}.{now}", inner.issued);
    inner.tokens.insert(
        access_token.clone(),
        Token {
            caller: Caller {
                email: claims.iss,
                scopes,
            },
            expires_at: now + TOKEN_LIFE_SECS,
        },
    );
    json(
        200,
        json!({
            "access_token": access_token,
            "expires_in": TOKEN_LIFE_SECS,
            "token_type": "Bearer",
        }),
    )
}
