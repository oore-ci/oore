//! API keys, the tokens signed with them and what a key's role may do.
//!
//! Tokens follow
//! <https://developer.apple.com/documentation/appstoreconnectapi/generating-tokens-for-api-requests>:
//! an ES256 JWT whose header names the key (`kid`) and whose payload names
//! the issuer (`iss`), the audience `appstoreconnect-v1`, and a lifetime
//! (`exp` minus `iat`) of at most 20 minutes. A `scope` claim limits the
//! token to the requests it lists.

use std::collections::{BTreeMap, HashMap};

use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;

use super::errors::{Outcome, forbidden, not_authorized, rate_limited};
use crate::keys;

const AUDIENCE: &str = "appstoreconnect-v1";
/// "App Store Connect rejects a token with a lifetime greater than 20
/// minutes." The longer tokens Apple takes for Xcode Cloud reads are not
/// modelled.
const LONGEST_TOKEN_SECS: i64 = 20 * 60;
const HOUR_SECS: i64 = 3600;

/// The role a team key was made with. Apple has more; these are the ones
/// whose difference matters to a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// May do everything.
    Admin,
    /// Manages apps, versions, review submissions, TestFlight and signing.
    AppManager,
    /// Uploads builds and manages TestFlight. May not edit a version, submit
    /// it for review or change certificates, profiles, devices or bundle IDs.
    Developer,
    /// Sales reports only: none of the endpoints here.
    Sales,
}

/// What a test needs to sign tokens as a key the stand-in knows.
#[derive(Debug, Clone)]
pub struct ApiKey {
    pub key_id: String,
    pub issuer_id: String,
    /// The `.p8` to give Oore: [`keys::APPLE_API_KEY_PRIVATE`].
    pub private_key_pem: &'static str,
}

#[derive(Debug, Clone)]
struct Known {
    issuer_id: String,
    role: Role,
    revoked: bool,
    /// When each request of the last hour was made.
    calls: Vec<i64>,
}

/// The team's API keys.
pub struct Keys {
    known: HashMap<String, Known>,
    /// Requests a key may make in a rolling hour. Apple's example shows 3500
    /// and says "actual limits can vary".
    pub hourly_limit: u32,
}

impl Default for Keys {
    fn default() -> Self {
        Self {
            known: HashMap::new(),
            hourly_limit: 3600,
        }
    }
}

#[derive(Deserialize)]
struct Claims {
    #[serde(default)]
    iss: String,
    iat: i64,
    exp: i64,
    #[serde(default)]
    aud: String,
    scope: Option<Vec<String>>,
}

/// The key a request came with, once its token passed.
#[derive(Debug, Clone)]
pub struct Caller {
    pub key_id: String,
    pub role: Role,
}

impl Keys {
    pub fn add(&mut self, key_id: &str, issuer_id: &str, role: Role) -> ApiKey {
        self.known.insert(
            key_id.to_string(),
            Known {
                issuer_id: issuer_id.to_string(),
                role,
                revoked: false,
                calls: Vec::new(),
            },
        );
        ApiKey {
            key_id: key_id.to_string(),
            issuer_id: issuer_id.to_string(),
            private_key_pem: keys::APPLE_API_KEY_PRIVATE,
        }
    }

    /// Revokes a key as on the Keys page. "Once you revoke an API key, you
    /// can't reinstate it."
    pub fn revoke(&mut self, key_id: &str) {
        if let Some(key) = self.known.get_mut(key_id) {
            key.revoked = true;
        }
    }

    /// Whether altool could sign in with this key.
    pub fn usable(&self, key_id: &str, issuer_id: &str) -> Option<Role> {
        self.known
            .get(key_id)
            .filter(|key| !key.revoked && key.issuer_id == issuer_id)
            .map(|key| key.role)
    }

    /// Checks a bearer token. Every failure is the same 401: Apple does not
    /// say which part of the token it disliked.
    ///
    /// Not documented: that a revoked key answers 401. Apple's status code
    /// table files a revoked key under 403, while its OpenAPI document gives
    /// every operation a 401 "Unauthorized" answer and none says which of the
    /// two a revoked key gets. 401 `NOT_AUTHORIZED` is what is seen.
    pub fn verify(
        &self,
        token: Option<&str>,
        now: i64,
        method: &str,
        path: &str,
        query: &[(String, String)],
    ) -> Outcome<Caller> {
        let token = token.ok_or_else(not_authorized)?;
        let header = jsonwebtoken::decode_header(token).map_err(|_| not_authorized())?;
        let typed = header.typ.as_deref().is_none_or(|typ| typ == "JWT");
        if header.alg != Algorithm::ES256 || !typed {
            return Err(not_authorized());
        }
        let key_id = header.kid.ok_or_else(not_authorized)?;
        let known = self.known.get(&key_id).ok_or_else(not_authorized)?;
        let key = DecodingKey::from_ec_pem(keys::APPLE_API_KEY_PUBLIC.as_bytes())
            .expect("the stand-in's own key");
        // The clock is the stand-in's, so the dates are checked below.
        let mut signed = Validation::new(Algorithm::ES256);
        signed.validate_exp = false;
        signed.validate_aud = false;
        signed.required_spec_claims.clear();
        let claims = jsonwebtoken::decode::<Claims>(token, &key, &signed)
            .map_err(|_| not_authorized())?
            .claims;
        let fresh = claims.exp > now && claims.exp - claims.iat <= LONGEST_TOKEN_SECS;
        if known.revoked || claims.iss != known.issuer_id || claims.aud != AUDIENCE || !fresh {
            return Err(not_authorized());
        }
        if let Some(scope) = &claims.scope
            && !scope
                .iter()
                .any(|entry| scope_allows(entry, method, path, query))
        {
            return Err(not_authorized());
        }
        Ok(Caller {
            key_id,
            role: known.role,
        })
    }

    /// Counts one request against the key's rolling hour and returns the
    /// `X-Rate-Limit` value, or the 429 once the hour is used up.
    pub fn count(&mut self, key_id: &str, now: i64) -> (String, Outcome<()>) {
        let limit = self.hourly_limit as usize;
        let Some(key) = self.known.get_mut(key_id) else {
            return (rate_header(limit, limit), Ok(()));
        };
        key.calls.retain(|at| *at > now - HOUR_SECS);
        if key.calls.len() >= limit {
            return (rate_header(limit, 0), Err(rate_limited()));
        }
        key.calls.push(now);
        (rate_header(limit, limit - key.calls.len()), Ok(()))
    }
}

/// "Every response from the API includes an `X-Rate-Limit` HTTP header. Its
/// value has the form: `user-hour-lim:3500;user-hour-rem:500;`"
fn rate_header(limit: usize, left: usize) -> String {
    format!("user-hour-lim:{limit};user-hour-rem:{left};")
}

/// Whether a scope entry such as `GET /v1/apps?filter[platform]=IOS` covers
/// a request. "The order of query parameters isn't important. Additionally,
/// App Store Connect ignores the following query parameters when it checks
/// the scope: limit, cursor, and sort."
fn scope_allows(entry: &str, method: &str, path: &str, query: &[(String, String)]) -> bool {
    let Some((entry_method, target)) = entry.trim().split_once(' ') else {
        return false;
    };
    let (entry_path, entry_query) = target.split_once('?').unwrap_or((target, ""));
    let checked = |pairs: Vec<(String, String)>| -> BTreeMap<String, String> {
        pairs
            .into_iter()
            .filter(|(name, _)| !matches!(name.as_str(), "limit" | "cursor" | "sort"))
            .collect()
    };
    let entry_pairs = entry_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (name.to_string(), value.to_string())
        })
        .collect();
    entry_method.eq_ignore_ascii_case(method)
        && entry_path == path
        && checked(entry_pairs) == checked(query.to_vec())
}

const PROVISIONING: [&str; 5] = [
    "certificates",
    "profiles",
    "devices",
    "bundleIds",
    "bundleIdCapabilities",
];
const TESTFLIGHT: [&str; 6] = [
    "builds",
    "betaGroups",
    "betaTesters",
    "betaBuildLocalizations",
    "betaAppReviewSubmissions",
    "buildBetaDetails",
];

/// Whether a role may make a request, after the role table at
/// <https://developer.apple.com/help/app-store-connect/reference/role-permissions>:
/// only Admin reads users; Admin and App Manager edit versions and submit
/// them for review; Developer also uploads builds and manages TestFlight.
///
/// Not documented: how the table maps to each endpoint, and what a
/// Developer key may do with certificates, profiles, devices and bundle IDs.
/// Here it may read them and change none.
pub fn permit(role: Role, method: &str, kind: &str) -> Outcome<()> {
    let reading = method == "GET";
    let allowed = match role {
        Role::Admin => true,
        Role::AppManager => kind != "users",
        Role::Developer => kind != "users" && (reading || TESTFLIGHT.contains(&kind)),
        Role::Sales => false,
    };
    // A Developer key reads signing assets and may not change them.
    let allowed = allowed && (reading || role != Role::Developer || !PROVISIONING.contains(&kind));
    if allowed { Ok(()) } else { Err(forbidden()) }
}
