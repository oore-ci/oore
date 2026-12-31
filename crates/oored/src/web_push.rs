//! Web push for the tester portal installed on a home screen: testers who
//! turn on notifications hear about each new installable build of their
//! apps, and about builds sent to their tester group.
//!
//! Messages are encrypted per RFC 8291 (`aes128gcm`) and signed with the
//! instance's VAPID key (RFC 8292), which is created on first use.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures_util::{StreamExt, stream};
use oore_contract::{WebPushConfig, WebPushSubscriptionRequest, WebPushUnsubscribeRequest};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use ring::{aead, agreement, hkdf};
use serde::Deserialize;
use sqlx::{FromRow, Row, SqlitePool};
use tokio::sync::broadcast::{Receiver, error::RecvError};
use tokio::task::JoinSet;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::AppState;
use crate::crypto;
use crate::extractors::AuthUser;
use crate::scheduler::{BuildStateEvent, Scheduler};
use crate::util::{
    ApiFailure, ApiResult, bad_gateway, bad_request, log_internal_err,
    map_store_error as store_error, now_unix,
};

const RECORD_SIZE: u32 = 4096;
const PUSH_TTL_SECS: u32 = 24 * 60 * 60;
/// How often finished builds are looked for. A build that succeeds is
/// announced at once.
const NOTIFIER_INTERVAL: Duration = Duration::from_secs(30);
/// Looks for finished builds under way at once, and builds that one of them
/// announces at once. A build that succeeds while a push service hangs gets a
/// look of its own.
const PASSES_AT_ONCE: usize = 4;
const BUILDS_AT_ONCE: usize = 2;
/// Messages of one announcement on their way to one push service, such as
/// Apple's or Google's, and services sent to at once. Each service has its own
/// places, so that one that hangs holds back none of the others.
const SENDS_PER_SERVICE: usize = 16;
const SERVICES_AT_ONCE: usize = 4;
/// Builds that finished longer ago than this are not announced, so turning
/// the feature on does not replay history.
const ANNOUNCE_WINDOW_SECS: i64 = 60 * 60;
const MAX_ENDPOINT_LEN: usize = 2048;
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// What a notification says and where tapping it goes, as the service
/// worker reads it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PushMessage {
    pub title: String,
    pub body: String,
    /// A path in the web app, such as `/builds/b1`.
    pub url: String,
}

struct VapidKey {
    pair: EcdsaKeyPair,
    public_b64: String,
}

async fn vapid_key(pool: &SqlitePool, encryption_key: &[u8]) -> anyhow::Result<VapidKey> {
    let rng = SystemRandom::new();
    let existing = sqlx::query("SELECT private_key_enc FROM web_push_keys WHERE id = 1")
        .fetch_optional(pool)
        .await?;
    let pkcs8 = match existing {
        Some(row) => {
            let encoded =
                crypto::decrypt(&row.get::<String, _>("private_key_enc"), encryption_key)?;
            URL_SAFE_NO_PAD.decode(encoded)?
        }
        None => {
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
                .map_err(|_| anyhow::anyhow!("could not generate a VAPID key"))?;
            let pair =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
                    .map_err(|_| anyhow::anyhow!("generated VAPID key is invalid"))?;
            let public = URL_SAFE_NO_PAD.encode(pair.public_key().as_ref());
            let encrypted =
                crypto::encrypt(&URL_SAFE_NO_PAD.encode(pkcs8.as_ref()), encryption_key)?;
            sqlx::query(
                "INSERT OR IGNORE INTO web_push_keys (id, private_key_enc, public_key, created_at) \
                 VALUES (1, ?1, ?2, ?3)",
            )
            .bind(encrypted)
            .bind(public)
            .bind(now_unix())
            .execute(pool)
            .await?;
            // Another request may have won the insert; read back what is stored.
            return Box::pin(vapid_key(pool, encryption_key)).await;
        }
    };
    let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &pkcs8, &rng)
        .map_err(|_| anyhow::anyhow!("stored VAPID key is invalid"))?;
    let public_b64 = URL_SAFE_NO_PAD.encode(pair.public_key().as_ref());
    Ok(VapidKey { pair, public_b64 })
}

/// `Authorization` header value for a push service at `audience`.
fn vapid_authorization(key: &VapidKey, audience: &str, now: i64) -> anyhow::Result<String> {
    let header = URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
    let claims = URL_SAFE_NO_PAD.encode(
        serde_json::json!({
            "aud": audience,
            "exp": now + 12 * 60 * 60,
            "sub": "https://oore.build",
        })
        .to_string(),
    );
    let signing_input = format!("{header}.{claims}");
    let signature = key
        .pair
        .sign(&SystemRandom::new(), signing_input.as_bytes())
        .map_err(|_| anyhow::anyhow!("could not sign the VAPID token"))?;
    Ok(format!(
        "vapid t={signing_input}.{}, k={}",
        URL_SAFE_NO_PAD.encode(signature.as_ref()),
        key.public_b64
    ))
}

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn hkdf_expand(prk: &hkdf::Prk, info: &[u8], len: usize) -> anyhow::Result<Vec<u8>> {
    let mut out = vec![0u8; len];
    prk.expand(&[info], Len(len))
        .and_then(|okm| okm.fill(&mut out))
        .map_err(|_| anyhow::anyhow!("HKDF expand failed"))?;
    Ok(out)
}

/// Encrypt `plaintext` for a subscription with `ua_public` (its p256dh key)
/// and `auth_secret`, with a given sender key and salt.
fn encrypt_with(
    plaintext: &[u8],
    ua_public: &[u8],
    auth_secret: &[u8],
    as_private: agreement::EphemeralPrivateKey,
    salt: [u8; 16],
) -> anyhow::Result<Vec<u8>> {
    let as_public = as_private
        .compute_public_key()
        .map_err(|_| anyhow::anyhow!("could not derive the sender key"))?;
    let as_public = as_public.as_ref().to_vec();
    let ecdh_secret = agreement::agree_ephemeral(
        as_private,
        &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, ua_public),
        |secret| secret.to_vec(),
    )
    .map_err(|_| anyhow::anyhow!("the subscription key is not a P-256 point"))?;

    let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth_secret).extract(&ecdh_secret);
    let mut key_info = b"WebPush: info\0".to_vec();
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(&as_public);
    let ikm = hkdf_expand(&prk_key, &key_info, 32)?;

    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(&ikm);
    let cek = hkdf_expand(&prk, b"Content-Encoding: aes128gcm\0", 16)?;
    let nonce = hkdf_expand(&prk, b"Content-Encoding: nonce\0", 12)?;

    let mut record = plaintext.to_vec();
    // One record, so this is the last: delimiter 2, no padding.
    record.push(2);
    let key = aead::LessSafeKey::new(
        aead::UnboundKey::new(&aead::AES_128_GCM, &cek)
            .map_err(|_| anyhow::anyhow!("bad content key"))?,
    );
    let nonce =
        aead::Nonce::try_assume_unique_for_key(&nonce).map_err(|_| anyhow::anyhow!("bad nonce"))?;
    key.seal_in_place_append_tag(nonce, aead::Aad::empty(), &mut record)
        .map_err(|_| anyhow::anyhow!("encryption failed"))?;

    let mut body = Vec::with_capacity(16 + 4 + 1 + as_public.len() + record.len());
    body.extend_from_slice(&salt);
    body.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    body.push(as_public.len() as u8);
    body.extend_from_slice(&as_public);
    body.extend_from_slice(&record);
    Ok(body)
}

fn encrypt(plaintext: &[u8], p256dh: &str, auth: &str) -> anyhow::Result<Vec<u8>> {
    let ua_public = URL_SAFE_NO_PAD.decode(p256dh.trim_end_matches('='))?;
    let auth_secret = URL_SAFE_NO_PAD.decode(auth.trim_end_matches('='))?;
    let rng = SystemRandom::new();
    let as_private = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng)
        .map_err(|_| anyhow::anyhow!("could not generate a sender key"))?;
    let mut salt = [0u8; 16];
    ring::rand::SecureRandom::fill(&rng, &mut salt)
        .map_err(|_| anyhow::anyhow!("could not generate a salt"))?;
    encrypt_with(plaintext, &ua_public, &auth_secret, as_private, salt)
}

fn audience(endpoint: &str) -> Option<String> {
    let url = url::Url::parse(endpoint).ok()?;
    Some(url.origin().ascii_serialization())
}

/// Why a push service gets no message.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Refused {
    /// The address can never be a push service: its subscriptions go.
    Never,
    /// It could not be looked up, or is not on the public internet today.
    Now,
}

#[cfg(test)]
static TEST_SERVICES: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// Lets tests stand a push service up on this machine, over plain HTTP.
#[cfg(test)]
fn allow_for_tests(origin: &str) {
    TEST_SERVICES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(origin.to_string());
}

#[cfg(test)]
fn allowed_for_tests(url: &url::Url) -> bool {
    let origin = url.origin().ascii_serialization();
    TEST_SERVICES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&origin)
}

#[cfg(not(test))]
fn allowed_for_tests(_url: &url::Url) -> bool {
    false
}

/// Whether `url` may be a push service by its looks alone: HTTPS, no user
/// name or password, and a host that is a name or a public address.
fn endpoint_allowed(url: &url::Url) -> bool {
    if allowed_for_tests(url) {
        return true;
    }
    let public = crate::notification_dispatch::is_public_notification_ip;
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && match url.host() {
            Some(url::Host::Domain(domain)) => {
                let domain = domain.trim_end_matches('.');
                !domain.is_empty() && !domain.eq_ignore_ascii_case("localhost")
            }
            Some(url::Host::Ipv4(ip)) => public(ip.into()),
            Some(url::Host::Ipv6(ip)) => public(ip.into()),
            None => false,
        }
}

/// A client for one push service. It connects only to the public addresses
/// the name has now, over HTTPS, and follows no redirect.
async fn service_client(origin: &str) -> Result<reqwest::Client, Refused> {
    let url = url::Url::parse(origin).map_err(|_| Refused::Never)?;
    if !endpoint_allowed(&url) {
        return Err(Refused::Never);
    }
    let mut builder = reqwest::Client::builder()
        .timeout(SEND_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy();
    if !allowed_for_tests(&url) {
        builder = builder.https_only(true);
        if let Some(url::Host::Domain(domain)) = url.host() {
            let port = url.port_or_known_default().ok_or(Refused::Never)?;
            let addresses: Vec<std::net::SocketAddr> =
                tokio::time::timeout(CONNECT_TIMEOUT, tokio::net::lookup_host((domain, port)))
                    .await
                    .map_err(|_| Refused::Now)?
                    .map_err(|_| Refused::Now)?
                    .collect();
            let public = crate::notification_dispatch::is_public_notification_ip;
            if addresses.is_empty() || !addresses.iter().all(|address| public(address.ip())) {
                return Err(Refused::Now);
            }
            builder = builder.resolve_to_addrs(domain, &addresses);
        }
    }
    builder.build().map_err(|_| Refused::Now)
}

#[derive(FromRow)]
struct Subscription {
    id: String,
    endpoint: String,
    p256dh: String,
    auth: String,
}

enum Sent {
    Delivered,
    /// The browser unsubscribed, or its keys cannot be used.
    Gone,
    Failed,
}

async fn send(
    client: &reqwest::Client,
    key: &VapidKey,
    audience: &str,
    subscription: &Subscription,
    payload: &[u8],
    now: i64,
) -> anyhow::Result<Sent> {
    let body = match encrypt(payload, &subscription.p256dh, &subscription.auth) {
        Ok(body) => body,
        Err(error) => {
            warn!(%error, "dropping a web push subscription with unusable keys");
            return Ok(Sent::Gone);
        }
    };
    let response = client
        .post(&subscription.endpoint)
        .header("Authorization", vapid_authorization(key, audience, now)?)
        .header("Content-Encoding", "aes128gcm")
        .header("Content-Type", "application/octet-stream")
        .header("TTL", PUSH_TTL_SECS.to_string())
        .header("Urgency", "normal")
        .body(body)
        .send()
        .await;
    Ok(match response {
        Ok(response) if response.status().is_success() => Sent::Delivered,
        Ok(response)
            if matches!(
                response.status(),
                reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE
            ) =>
        {
            debug!("web push subscription expired; removing it");
            Sent::Gone
        }
        Ok(response) => {
            warn!(status = %response.status(), "push service refused a notification");
            Sent::Failed
        }
        Err(error) => {
            warn!(%error, "failed to reach a push service");
            Sent::Failed
        }
    })
}

async fn send_to_users(
    pool: &SqlitePool,
    encryption_key: &[u8],
    user_ids: &[String],
    message: &PushMessage,
) -> anyhow::Result<usize> {
    if user_ids.is_empty() {
        return Ok(0);
    }
    let key = &vapid_key(pool, encryption_key).await?;
    let payload = &*serde_json::to_vec(message)?;
    let now = now_unix();
    let subscriptions: Vec<Subscription> = sqlx::query_as(
        "SELECT id, endpoint, p256dh, auth FROM web_push_subscriptions \
         WHERE user_id IN (SELECT value FROM json_each(?1))",
    )
    .bind(serde_json::to_string(user_ids)?)
    .fetch_all(pool)
    .await?;
    let mut services: HashMap<String, Vec<Subscription>> = HashMap::new();
    for subscription in subscriptions {
        if let Some(audience) = audience(&subscription.endpoint) {
            services.entry(audience).or_default().push(subscription);
        }
    }

    // Sends hold no database connection, and the results are written here one
    // after the other, so a big team never takes the pool from the requests.
    let mut sends = stream::iter(services)
        .map(|(audience, subscriptions)| {
            stream::once(async move {
                let client = service_client(&audience).await;
                (client, audience, subscriptions)
            })
            .map(move |(client, audience, subscriptions)| {
                if let Err(refused) = &client {
                    warn!(service = %audience, ?refused, "not sending to a push service");
                }
                let audience: Arc<str> = audience.into();
                stream::iter(subscriptions)
                    .map(move |subscription| {
                        let audience = Arc::clone(&audience);
                        let client = client.clone();
                        async move {
                            let sent = match client {
                                Ok(client) => {
                                    send(&client, key, &audience, &subscription, payload, now).await
                                }
                                Err(Refused::Never) => Ok(Sent::Gone),
                                Err(Refused::Now) => Ok(Sent::Failed),
                            };
                            (subscription.id, sent)
                        }
                    })
                    .buffer_unordered(SENDS_PER_SERVICE)
            })
            .flatten()
            .boxed()
        })
        .flatten_unordered(SERVICES_AT_ONCE);
    let mut delivered = Vec::new();
    while let Some((id, sent)) = sends.next().await {
        match sent {
            Ok(Sent::Delivered) => delivered.push(id),
            Ok(Sent::Gone) => {
                let _ = sqlx::query("DELETE FROM web_push_subscriptions WHERE id = ?1")
                    .bind(&id)
                    .execute(pool)
                    .await;
            }
            Ok(Sent::Failed) => {}
            Err(error) => warn!(%error, "failed to send a notification"),
        }
    }
    if !delivered.is_empty() {
        let _ = sqlx::query(
            "UPDATE web_push_subscriptions SET last_success_at = ?1 \
             WHERE id IN (SELECT value FROM json_each(?2))",
        )
        .bind(now)
        .bind(serde_json::to_string(&delivered)?)
        .execute(pool)
        .await;
    }
    Ok(delivered.len())
}

/// Push `message` to every browser these people subscribed, and wait.
pub async fn push_now(
    pool: &SqlitePool,
    encryption_key: &[u8],
    user_ids: &[String],
    message: &PushMessage,
) {
    if let Err(error) = send_to_users(pool, encryption_key, user_ids, message).await {
        warn!(%error, "failed to send web push notifications");
    }
}

/// Push `message` to every browser these people subscribed, in the
/// background.
pub fn push_to_users(state: &AppState, user_ids: &[String], message: &PushMessage) {
    let pool = state.db.clone();
    let key = state.encryption_key.to_vec();
    let user_ids = user_ids.to_vec();
    let message = message.clone();
    tokio::spawn(async move {
        push_now(&pool, &key, &user_ids, &message).await;
    });
}

/// People subscribed to push who can open `project_id`.
async fn subscribers_for_project(
    pool: &SqlitePool,
    project_id: &str,
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT DISTINCT s.user_id FROM web_push_subscriptions s JOIN users u ON u.id = s.user_id \
         WHERE u.status = 'active' AND u.kind = 'person' AND (u.role IN ('owner', 'admin') OR EXISTS ( \
           SELECT 1 FROM project_members pm WHERE pm.user_id = u.id AND pm.project_id = ?1))",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await
}

/// Installable builds that succeeded since `?1` and were not announced yet.
///
/// A build gets `finished_at` in the same write that makes it succeed, so the
/// time range alone finds them. The unary `+` keeps SQLite from using a status
/// index, which would read every succeeded build instead.
const NEW_BUILDS_SQL: &str = "SELECT b.id, b.project_id, b.build_number, b.version_name, b.branch, p.name AS project_name \
     FROM builds b JOIN projects p ON p.id = b.project_id \
     WHERE +b.status = 'succeeded' AND b.tester_pushed_at IS NULL \
       AND b.finished_at >= ?1 \
       AND EXISTS (SELECT 1 FROM artifacts a WHERE a.build_id = b.id \
         AND a.state = 'available' AND a.artifact_type IN ('apk', 'ipa')) \
     ORDER BY b.finished_at LIMIT 50";

/// Tell subscribed testers about builds that just succeeded with something
/// to install.
async fn announce_new_builds(pool: &SqlitePool, encryption_key: &[u8]) -> anyhow::Result<()> {
    let rows = sqlx::query(NEW_BUILDS_SQL)
        .bind(now_unix() - ANNOUNCE_WINDOW_SECS)
        .fetch_all(pool)
        .await?;
    stream::iter(rows)
        .for_each_concurrent(BUILDS_AT_ONCE, |row| async move {
            if let Err(error) = announce_build(pool, encryption_key, &row).await {
                warn!(%error, "failed to announce a new build to testers");
            }
        })
        .await;
    Ok(())
}

/// Marks the build before anything is sent, so that no tester hears about it
/// twice: not from another pass, nor after a stop half way.
async fn announce_build(
    pool: &SqlitePool,
    encryption_key: &[u8],
    row: &sqlx::sqlite::SqliteRow,
) -> anyhow::Result<()> {
    let build_id: String = row.get("id");
    let marked = sqlx::query(
        "UPDATE builds SET tester_pushed_at = ?1 WHERE id = ?2 AND tester_pushed_at IS NULL",
    )
    .bind(now_unix())
    .bind(&build_id)
    .execute(pool)
    .await?
    .rows_affected();
    if marked == 0 {
        return Ok(());
    }
    let users = subscribers_for_project(pool, &row.get::<String, _>("project_id")).await?;
    if users.is_empty() {
        return Ok(());
    }
    let project_name: String = row.get("project_name");
    let version: Option<String> = row.get("version_name");
    let branch: Option<String> = row.get("branch");
    let message = PushMessage {
        title: format!(
            "{project_name} {} is ready to test",
            version.unwrap_or_else(|| format!("#{}", row.get::<i64, _>("build_number")))
        ),
        body: branch
            .map(|branch| format!("Build #{} from {branch}", row.get::<i64, _>("build_number")))
            .unwrap_or_else(|| format!("Build #{}", row.get::<i64, _>("build_number"))),
        url: format!("/builds/{build_id}"),
    };
    send_to_users(pool, encryption_key, &users, &message).await?;
    Ok(())
}

/// Waits until a build succeeds. Its artifacts are ready by then: the runner
/// uploads them before it reports the build finished.
async fn build_succeeded(events: &mut Receiver<BuildStateEvent>) {
    loop {
        match events.recv().await {
            Ok(event) if event.to_status != "succeeded" => {}
            Ok(_) | Err(RecvError::Lagged(_)) => return,
            Err(RecvError::Closed) => std::future::pending().await,
        }
    }
}

pub fn start_web_push_notifier(pool: SqlitePool, scheduler: &Scheduler, encryption_key: Vec<u8>) {
    let mut events = scheduler.subscribe_events();
    let encryption_key: Arc<[u8]> = encryption_key.into();
    tokio::spawn(async move {
        let mut passes = JoinSet::new();
        let mut missed = false;
        let mut interval = tokio::time::interval(NOTIFIER_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                () = build_succeeded(&mut events) => {}
                Some(_) = passes.join_next(), if missed => {}
            }
            while passes.try_join_next().is_some() {}
            // Without a free place, look as soon as there is one.
            missed = passes.len() >= PASSES_AT_ONCE;
            if missed {
                continue;
            }
            let (pool, encryption_key) = (pool.clone(), Arc::clone(&encryption_key));
            passes.spawn(async move {
                if let Err(error) = announce_new_builds(&pool, &encryption_key).await {
                    warn!(%error, "failed to announce new builds to testers");
                }
            });
        }
    });
}

#[derive(Debug, Deserialize)]
pub struct WebPushConfigQuery {
    pub endpoint: Option<String>,
}

/// `GET /v1/web-push/config` — the VAPID key, and whether `endpoint` is
/// subscribed for the caller.
pub async fn get_config(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(query): Query<WebPushConfigQuery>,
) -> ApiResult<WebPushConfig> {
    let key = vapid_key(&state.db, &state.encryption_key)
        .await
        .map_err(log_internal_err(
            "web_push_unavailable",
            "Push notifications are not available",
        ))?;
    let subscribed = match query.endpoint {
        Some(endpoint) => sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM web_push_subscriptions WHERE endpoint = ?1 AND user_id = ?2)",
        )
        .bind(endpoint)
        .bind(&auth.0.user_id)
        .fetch_one(&state.db)
        .await
        .map_err(store_error("Failed to load push settings"))?,
        None => false,
    };
    Ok(Json(WebPushConfig {
        public_key: key.public_b64,
        subscribed,
    }))
}

fn valid_endpoint(endpoint: &str) -> bool {
    endpoint.len() <= MAX_ENDPOINT_LEN
        && url::Url::parse(endpoint).is_ok_and(|url| endpoint_allowed(&url))
}

/// `POST /v1/web-push/subscriptions` — subscribe this browser.
pub async fn subscribe(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<WebPushSubscriptionRequest>,
) -> Result<StatusCode, ApiFailure> {
    auth.require_manage()?;
    if !valid_endpoint(&req.endpoint)
        || URL_SAFE_NO_PAD
            .decode(req.p256dh.trim_end_matches('='))
            .map_or(true, |key| key.len() != 65)
        || URL_SAFE_NO_PAD
            .decode(req.auth.trim_end_matches('='))
            .map_or(true, |secret| secret.len() != 16)
    {
        return Err(bad_request(
            "invalid_input",
            "The push subscription is not valid",
        ));
    }
    // The address alone does not move a subscription to someone else: only
    // the browser that made it has its keys, so the keys must match too.
    let saved = sqlx::query(
        "INSERT INTO web_push_subscriptions (id, user_id, endpoint, p256dh, auth, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
         ON CONFLICT (endpoint) DO UPDATE SET user_id = excluded.user_id, \
           p256dh = excluded.p256dh, auth = excluded.auth \
         WHERE web_push_subscriptions.user_id = excluded.user_id \
            OR (rtrim(web_push_subscriptions.p256dh, '=') = rtrim(excluded.p256dh, '=') \
                AND rtrim(web_push_subscriptions.auth, '=') = rtrim(excluded.auth, '='))",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&auth.0.user_id)
    .bind(&req.endpoint)
    .bind(&req.p256dh)
    .bind(&req.auth)
    .bind(now_unix())
    .execute(&state.db)
    .await
    .map_err(store_error("Failed to save the push subscription"))?
    .rows_affected();
    if saved == 0 {
        return Err(bad_request(
            "invalid_input",
            "The push subscription is not valid",
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/web-push/unsubscribe` — stop pushing to this browser.
pub async fn unsubscribe(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Json(req): Json<WebPushUnsubscribeRequest>,
) -> Result<StatusCode, ApiFailure> {
    auth.require_manage()?;
    sqlx::query("DELETE FROM web_push_subscriptions WHERE endpoint = ?1 AND user_id = ?2")
        .bind(&req.endpoint)
        .bind(&auth.0.user_id)
        .execute(&state.db)
        .await
        .map_err(store_error("Failed to remove the push subscription"))?;
    Ok(StatusCode::NO_CONTENT)
}

/// `POST /v1/web-push/test` — send a test notification to the caller.
pub async fn send_test(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> Result<StatusCode, ApiFailure> {
    auth.require_manage()?;
    let delivered = send_to_users(
        &state.db,
        &state.encryption_key,
        std::slice::from_ref(&auth.0.user_id),
        &PushMessage {
            title: "Notifications are on".to_string(),
            body: "You will hear about new builds here.".to_string(),
            url: "/".to_string(),
        },
    )
    .await
    .map_err(|e| {
        warn!(error = %e, "failed to send a test push");
        bad_gateway("web_push_failed", "The test notification could not be sent")
    })?;
    if delivered == 0 {
        return Err(bad_gateway(
            "web_push_failed",
            "The test notification reached no browser. Turn notifications on again in this one.",
        ));
    }
    Ok(StatusCode::ACCEPTED)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A browser's side of RFC 8291: decrypt what `encrypt_with` sent.
    fn decrypt(
        body: &[u8],
        ua_private: agreement::EphemeralPrivateKey,
        ua_public: &[u8],
        auth: &[u8],
    ) -> Vec<u8> {
        let salt = &body[..16];
        let id_len = body[20] as usize;
        let as_public = &body[21..21 + id_len];
        let ecdh_secret = agreement::agree_ephemeral(
            ua_private,
            &agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, as_public),
            |secret| secret.to_vec(),
        )
        .unwrap();
        let prk_key = hkdf::Salt::new(hkdf::HKDF_SHA256, auth).extract(&ecdh_secret);
        let mut key_info = b"WebPush: info\0".to_vec();
        key_info.extend_from_slice(ua_public);
        key_info.extend_from_slice(as_public);
        let ikm = hkdf_expand(&prk_key, &key_info, 32).unwrap();
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
        let cek = hkdf_expand(&prk, b"Content-Encoding: aes128gcm\0", 16).unwrap();
        let nonce = hkdf_expand(&prk, b"Content-Encoding: nonce\0", 12).unwrap();
        let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &cek).unwrap());
        let mut record = body[21 + id_len..].to_vec();
        let plain = key
            .open_in_place(
                aead::Nonce::try_assume_unique_for_key(&nonce).unwrap(),
                aead::Aad::empty(),
                &mut record,
            )
            .unwrap();
        plain.to_vec()
    }

    #[test]
    fn a_subscriber_can_decrypt_the_message() {
        let rng = SystemRandom::new();
        let ua_private =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let ua_public = ua_private.compute_public_key().unwrap().as_ref().to_vec();
        let auth = [7u8; 16];
        let salt = [9u8; 16];
        let as_private =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng).unwrap();
        let plaintext = b"When I grow up, I want to be a watermelon";
        let body = encrypt_with(plaintext, &ua_public, &auth, as_private, salt).unwrap();
        assert_eq!(&body[..16], &salt);
        assert_eq!(u32::from_be_bytes(body[16..20].try_into().unwrap()), 4096);
        assert_eq!(body[20], 65);
        let mut expected = plaintext.to_vec();
        expected.push(2);
        assert_eq!(decrypt(&body, ua_private, &ua_public, &auth), expected);
    }

    #[test]
    fn audience_is_the_push_service_origin() {
        assert_eq!(
            audience("https://fcm.googleapis.com/fcm/send/abc").as_deref(),
            Some("https://fcm.googleapis.com")
        );
        assert!(valid_endpoint("https://web.push.apple.com/abc"));
        assert!(!valid_endpoint("http://example.com/abc"));
    }

    #[test]
    fn vapid_header_names_its_key() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let public_b64 = URL_SAFE_NO_PAD.encode(pair.public_key().as_ref());
        let key = VapidKey { pair, public_b64 };
        let header = vapid_authorization(&key, "https://push.example", 0).unwrap();
        assert!(header.starts_with("vapid t="));
        assert!(header.ends_with(&format!("k={}", key.public_b64)));
    }

    async fn announce_pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, created_at, updated_at) \
             VALUES ('u1', 'dev@example.com', 'sub', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Kite', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'Android', 0, 0)",
        ])
        .await
    }

    async fn build(pool: &SqlitePool, id: &str, status: &str, finished_at: Option<i64>) {
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
                 config_snapshot, queued_at, finished_at, created_at, updated_at) \
             VALUES (?1, 'p1', 'pl1', (SELECT COUNT(*) + 1 FROM builds), ?2, 'manual', '{}', 0, ?3, 0, 0)",
        )
        .bind(id)
        .bind(status)
        .bind(finished_at)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn artifact(pool: &SqlitePool, build_id: &str, artifact_type: &str, state: &str) {
        sqlx::query(
            "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, created_at, state) \
             VALUES ('art-' || ?1, ?1, 'app', ?2, 'k', 0, ?3)",
        )
        .bind(build_id)
        .bind(artifact_type)
        .bind(state)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Runs one scan and returns every build announced so far, by name.
    async fn announced(pool: &SqlitePool) -> Vec<String> {
        announce_new_builds(pool, &[7u8; 32]).await.unwrap();
        sqlx::query_scalar("SELECT id FROM builds WHERE tester_pushed_at IS NOT NULL ORDER BY id")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn the_announcement_scan_reads_only_recently_finished_builds() {
        let pool = announce_pool().await;
        let plan: Vec<String> = sqlx::query(sqlx::AssertSqlSafe(format!(
            "EXPLAIN QUERY PLAN {NEW_BUILDS_SQL}"
        )))
        .bind(0_i64)
        .fetch_all(&pool)
        .await
        .unwrap()
        .iter()
        .map(|row| row.get("detail"))
        .collect();
        assert_eq!(
            plan[0], "SEARCH b USING INDEX idx_builds_finished_at (finished_at>?)",
            "{plan:#?}"
        );
        assert!(
            !plan.iter().any(|detail| detail.contains("TEMP B-TREE")),
            "{plan:#?}"
        );
    }

    #[tokio::test]
    async fn only_new_installable_successes_are_announced() {
        let pool = announce_pool().await;
        let recent = Some(now_unix() - 60);
        let old = Some(now_unix() - 2 * ANNOUNCE_WINDOW_SECS);
        for (id, status, finished_at, artifact_type, state) in [
            ("apk", "succeeded", recent, "apk", "available"),
            ("ipa", "succeeded", recent, "ipa", "available"),
            ("aab", "succeeded", recent, "aab", "available"),
            ("uploading", "succeeded", recent, "apk", "pending"),
            ("failed", "failed", recent, "apk", "available"),
            ("old", "succeeded", old, "apk", "available"),
        ] {
            build(&pool, id, status, finished_at).await;
            artifact(&pool, id, artifact_type, state).await;
        }
        assert_eq!(announced(&pool).await, ["apk", "ipa"]);

        // The scan finds a build by finished_at, so succeeding must set it.
        build(&pool, "running", "running", None).await;
        artifact(&pool, "running", "apk", "available").await;
        assert_eq!(announced(&pool).await, ["apk", "ipa"]);
        crate::builds::transition_build(
            &pool,
            "running",
            oore_contract::BuildStatus::Succeeded,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(announced(&pool).await, ["apk", "ipa", "running"]);
    }

    #[tokio::test]
    async fn a_backlog_is_announced_oldest_first_in_batches() {
        let pool = announce_pool().await;
        let now = now_unix();
        for number in 1..=52 {
            let id = format!("b{number:02}");
            build(&pool, &id, "succeeded", Some(now - number)).await;
            artifact(&pool, &id, "apk", "available").await;
        }
        let ids = |from: i64| -> Vec<String> { (from..=52).map(|n| format!("b{n:02}")).collect() };
        assert_eq!(announced(&pool).await, ids(3));
        assert_eq!(announced(&pool).await, ids(1));
    }
}

#[cfg(test)]
mod send_tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use axum::Router;

    use super::*;

    const KEY: [u8; 32] = [7u8; 32];

    /// A push service that counts the push messages each device gets. It
    /// answers a path under `/gone` with 410, one under `/busy` with 503, one
    /// under `/slow` after a while, and one under `/hangs` never. Any other
    /// request is no message to a device: one can come from a test running
    /// next to this one that still sends to a port it had before.
    #[derive(Default)]
    struct Service {
        got: Mutex<BTreeMap<String, usize>>,
        open: Mutex<(usize, usize)>,
        heard: tokio::sync::Notify,
    }

    impl Service {
        async fn start() -> (Arc<Self>, String) {
            let service = Arc::new(Self::default());
            let app = Router::new()
                .fallback(answer)
                .with_state(Arc::clone(&service));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            allow_for_tests(&base);
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (service, base)
        }

        fn got(&self) -> BTreeMap<String, usize> {
            self.got.lock().unwrap().clone()
        }

        /// Waits until `devices` of them got a message.
        async fn reached(&self, devices: usize) {
            tokio::time::timeout(Duration::from_secs(10), async {
                while self.got.lock().unwrap().len() < devices {
                    self.heard.notified().await;
                }
            })
            .await
            .expect("the messages did not arrive");
        }
    }

    async fn answer(
        State(service): State<Arc<Service>>,
        uri: axum::http::Uri,
        headers: axum::http::HeaderMap,
    ) -> StatusCode {
        if headers
            .get("content-encoding")
            .is_none_or(|v| v != "aes128gcm")
        {
            return StatusCode::NOT_FOUND;
        }
        *service
            .got
            .lock()
            .unwrap()
            .entry(uri.path().to_string())
            .or_default() += 1;
        {
            let mut open = service.open.lock().unwrap();
            open.0 += 1;
            open.1 = open.1.max(open.0);
        }
        service.heard.notify_one();
        if uri.path().starts_with("/hangs") {
            std::future::pending::<()>().await;
        }
        let slow = uri.path().starts_with("/slow");
        tokio::time::sleep(Duration::from_millis(if slow { 200 } else { 5 })).await;
        service.open.lock().unwrap().0 -= 1;
        match uri.path() {
            path if path.starts_with("/gone") => StatusCode::GONE,
            path if path.starts_with("/busy") => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::CREATED,
        }
    }

    /// `u1` owns the instance, `u2` is a developer outside the project.
    async fn pool() -> SqlitePool {
        crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) VALUES \
             ('u1', 'lead@example.com', 'sub1', 'owner', 0, 0), \
             ('u2', 'dev@example.com', 'sub2', 'developer', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Kite', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'Android', 0, 0)",
        ])
        .await
    }

    async fn device(pool: &SqlitePool, user: &str, endpoint: String) {
        let private =
            agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &SystemRandom::new())
                .unwrap();
        let public = private.compute_public_key().unwrap();
        sqlx::query(
            "INSERT INTO web_push_subscriptions (id, user_id, endpoint, p256dh, auth, created_at) \
             VALUES (?1, ?2, ?1, ?3, ?4, 0)",
        )
        .bind(endpoint)
        .bind(user)
        .bind(URL_SAFE_NO_PAD.encode(public.as_ref()))
        .bind(URL_SAFE_NO_PAD.encode([1u8; 16]))
        .execute(pool)
        .await
        .unwrap();
    }

    async fn new_build(pool: &SqlitePool, id: &str) {
        sqlx::query(
            "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, \
                 config_snapshot, queued_at, finished_at, created_at, updated_at) \
             VALUES (?1, 'p1', 'pl1', (SELECT COUNT(*) + 1 FROM builds), 'succeeded', 'manual', \
                 '{}', 0, ?2, 0, 0)",
        )
        .bind(id)
        .bind(now_unix())
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO artifacts (id, build_id, name, artifact_type, file_path, created_at, state) \
             VALUES ('art-' || ?1, ?1, 'app', 'apk', 'k', 0, 'available')",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// The paths of the devices that still are subscribed, and of those a
    /// message was delivered to.
    async fn subscribed(pool: &SqlitePool, base: &str) -> (Vec<String>, Vec<String>) {
        let rows: Vec<(String, Option<i64>)> =
            sqlx::query_as("SELECT id, last_success_at FROM web_push_subscriptions ORDER BY id")
                .fetch_all(pool)
                .await
                .unwrap();
        let paths = |rows: Vec<&(String, Option<i64>)>| {
            let path = |(id, _): &(String, _)| id.strip_prefix(base).unwrap().to_string();
            rows.into_iter().map(path).collect::<Vec<_>>()
        };
        (
            paths(rows.iter().collect()),
            paths(rows.iter().filter(|(_, at)| at.is_some()).collect()),
        )
    }

    #[tokio::test]
    async fn two_passes_at_once_tell_every_device_once_and_a_few_at_a_time() {
        let (service, base) = Service::start().await;
        let pool = pool().await;
        for n in 0..50 {
            device(&pool, "u1", format!("{base}/ok/{n}")).await;
        }
        device(&pool, "u2", format!("{base}/outsider")).await;
        new_build(&pool, "b1").await;
        let (one, two) = tokio::join!(
            announce_new_builds(&pool, &KEY),
            announce_new_builds(&pool, &KEY)
        );
        one.unwrap();
        two.unwrap();
        announce_new_builds(&pool, &KEY).await.unwrap();

        let got = service.got();
        assert_eq!(got.len(), 50);
        assert!(got.values().all(|&times| times == 1), "{got:?}");
        assert!(!got.contains_key("/outsider"));
        assert!(service.open.lock().unwrap().1 <= SENDS_PER_SERVICE);
    }

    #[tokio::test]
    async fn gone_devices_are_removed_and_a_refused_message_is_not_sent_again() {
        let (service, base) = Service::start().await;
        let pool = pool().await;
        for path in ["/busy/1", "/gone/1", "/ok/1"] {
            device(&pool, "u1", format!("{base}{path}")).await;
        }
        device(&pool, "u1", format!("{base}/unusable-keys")).await;
        sqlx::query("UPDATE web_push_subscriptions SET p256dh = 'AAAA' WHERE id LIKE '%unusable%'")
            .execute(&pool)
            .await
            .unwrap();
        new_build(&pool, "b1").await;
        announce_new_builds(&pool, &KEY).await.unwrap();
        announce_new_builds(&pool, &KEY).await.unwrap();

        let (left, delivered) = subscribed(&pool, &base).await;
        assert_eq!(left, ["/busy/1", "/ok/1"]);
        assert_eq!(delivered, ["/ok/1"]);
        assert_eq!(service.got().into_values().collect::<Vec<_>>(), [1, 1, 1]);
    }

    #[tokio::test]
    async fn a_service_that_hangs_holds_back_neither_the_others_nor_a_stop() {
        let (hanging, hanging_base) = Service::start().await;
        let (service, base) = Service::start().await;
        let pool = pool().await;
        for n in 0..40 {
            device(&pool, "u1", format!("{hanging_base}/hangs/{n}")).await;
            device(&pool, "u1", format!("{base}/ok/{n}")).await;
        }
        new_build(&pool, "b1").await;
        // Stopped half way: the working service was served, the other was not.
        tokio::select! {
            _ = announce_new_builds(&pool, &KEY) => panic!("the hanging service answered"),
            () = async { tokio::join!(service.reached(40), hanging.reached(16)); } => {}
        }
        let before = (hanging.got(), service.got());
        assert_eq!(before.0.len(), SENDS_PER_SERVICE);
        // What starts after the stop tells no one a second time.
        announce_new_builds(&pool, &KEY).await.unwrap();
        assert_eq!((hanging.got(), service.got()), before);
        assert!(before.1.values().all(|&times| times == 1));
    }

    #[tokio::test]
    async fn a_build_that_succeeds_is_announced_without_waiting_for_the_next_look() {
        let (service, base) = Service::start().await;
        let pool = pool().await;
        device(&pool, "u1", format!("{base}/ok/1")).await;
        // Its first message is still open when the second build succeeds.
        device(&pool, "u1", format!("{base}/hangs/1")).await;
        new_build(&pool, "first").await;
        let scheduler = Scheduler::new(16);
        start_web_push_notifier(pool.clone(), &scheduler, KEY.to_vec());
        // The first look is at start; the next is half a minute later, after
        // `reached` gives up.
        service.reached(2).await;
        device(&pool, "u1", format!("{base}/ok/2")).await;
        new_build(&pool, "second").await;
        for status in ["failed", "succeeded"] {
            scheduler.publish_event(BuildStateEvent {
                build_id: "second".to_string(),
                to_status: status.to_string(),
                timestamp: now_unix(),
            });
        }
        service.reached(3).await;
    }

    #[tokio::test]
    async fn a_burst_of_builds_waits_for_a_free_place_not_for_the_next_look() {
        let (service, base) = Service::start().await;
        let pool = pool().await;
        device(&pool, "u1", format!("{base}/slow/1")).await;
        let scheduler = Scheduler::new(16);
        start_web_push_notifier(pool.clone(), &scheduler, KEY.to_vec());
        for build in 0..3 * PASSES_AT_ONCE {
            new_build(&pool, &format!("b{build}")).await;
            scheduler.publish_event(BuildStateEvent {
                build_id: format!("b{build}"),
                to_status: "succeeded".to_string(),
                timestamp: now_unix(),
            });
            tokio::task::yield_now().await;
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            while service.got().values().sum::<usize>() < 3 * PASSES_AT_ONCE {
                service.heard.notified().await;
            }
        })
        .await
        .expect("some builds waited for the next look");
    }
    const USERS: &str = "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) VALUES \
         ('u1', 'lead@example.com', 'sub1', 'owner', 0, 0), \
         ('u2', 'dev@example.com', 'sub2', 'developer', 0, 0)";

    fn browser_keys(seed: u8) -> (String, String) {
        let mut point = [seed; 65];
        point[0] = 4;
        (
            URL_SAFE_NO_PAD.encode(point),
            URL_SAFE_NO_PAD.encode([seed; 16]),
        )
    }

    async fn subscribe_as(
        daemon: &crate::store::test_db::TestDaemon,
        token: &str,
        endpoint: &str,
        seed: u8,
    ) -> u16 {
        let (p256dh, auth) = browser_keys(seed);
        daemon
            .request(
                "POST",
                Some(token),
                "/v1/web-push/subscriptions",
                Some(serde_json::json!({ "endpoint": endpoint, "p256dh": p256dh, "auth": auth })),
            )
            .await
            .0
    }

    #[tokio::test]
    async fn a_subscription_names_a_public_push_service() {
        let daemon = crate::store::test_db::TestDaemon::start(&[USERS]).await;
        let token = daemon.session("u2").await;
        for endpoint in [
            "https://127.0.0.1:8443/push",
            "https://localhost:8443/push",
            "https://10.0.0.5/push",
            "https://[fd00::1]/push",
            "http://fcm.googleapis.com/fcm/send/abc",
        ] {
            assert_eq!(
                subscribe_as(&daemon, &token, endpoint, 1).await,
                400,
                "{endpoint}"
            );
        }
        for endpoint in [
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://web.push.apple.com/abc",
            "https://updates.push.services.mozilla.com/wpush/v2/abc",
        ] {
            assert_eq!(
                subscribe_as(&daemon, &token, endpoint, 1).await,
                204,
                "{endpoint}"
            );
        }
    }

    #[tokio::test]
    async fn names_that_are_this_machine_are_refused_for_good() {
        for origin in [
            "https://localhost",
            "https://127.0.0.1",
            "https://[::1]",
            "https://169.254.169.254",
            "http://example.com",
        ] {
            assert_eq!(
                service_client(origin).await.err(),
                Some(Refused::Never),
                "{origin}"
            );
        }
    }

    #[tokio::test]
    async fn a_subscription_moves_only_with_its_keys() {
        let daemon = crate::store::test_db::TestDaemon::start(&[USERS]).await;
        let (lead, dev) = (daemon.session("u1").await, daemon.session("u2").await);
        let endpoint = "https://fcm.googleapis.com/fcm/send/abc";
        let owner = || async {
            sqlx::query_as::<_, (String, String)>(
                "SELECT user_id, auth FROM web_push_subscriptions WHERE endpoint = ?1",
            )
            .bind(endpoint)
            .fetch_one(&daemon.pool)
            .await
            .unwrap()
        };
        assert_eq!(subscribe_as(&daemon, &lead, endpoint, 1).await, 204);

        // Another person with other keys.
        assert_eq!(subscribe_as(&daemon, &dev, endpoint, 2).await, 400);
        assert_eq!(owner().await, ("u1".to_string(), browser_keys(1).1));

        // The same browser, after another person signed in on it.
        assert_eq!(subscribe_as(&daemon, &dev, endpoint, 1).await, 204);
        assert_eq!(owner().await.0, "u2");

        // The owner may replace their own keys.
        assert_eq!(subscribe_as(&daemon, &dev, endpoint, 3).await, 204);
        assert_eq!(owner().await, ("u2".to_string(), browser_keys(3).1));
    }
}
