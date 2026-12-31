//! Signing in through the real router: from this machine, through a trusted
//! proxy, with a recovery link and with an identity provider.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, Form, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use oore_contract::{OidcConfigRecord, OidcSecretRecord, SetupSessionRecord, SetupState};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use tower::ServiceExt;

use crate::local_recovery::RecoveryCapabilityStore;
use crate::store::{SetupStore, test_db};

const KEY: [u8; 32] = [7; 32];
const HERE: &str = "127.0.0.1";
const ELSEWHERE: &str = "198.51.100.9";
const PROXY: &str = "203.0.113.7";
const PROOF: &str = "the-shared-proof";
const EMAIL_HEADER: &str = "x-staff-email";

/// An active owner, someone invited, someone disabled and a service account.
const PEOPLE: &str = "INSERT INTO users \
     (id, email, oidc_subject, role, status, kind, created_at, updated_at) VALUES \
     ('own', 'owner@example.com', 'local::owner@example.com', 'owner', 'active', 'person', 0, 0), \
     ('inv', 'Ada@example.com', 'invited:1', 'developer', 'invited', 'person', 0, 0), \
     ('off', 'off@example.com', 'off-subject', 'admin', 'disabled', 'person', 0, 0), \
     ('bot', 'bot@example.com', 'bot-subject', 'admin', 'active', 'service', 0, 0)";

/// A daemon whose callers can come from any address, which a real local
/// connection cannot.
struct Daemon {
    router: Router,
    store: SetupStore,
    pool: SqlitePool,
    recovery: RecoveryCapabilityStore,
    _dir: tempfile::TempDir,
}

impl Daemon {
    /// A new Local Only instance that nobody has signed in to.
    async fn fresh() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data/oore.db");
        let store = SetupStore::connect(path.clone()).await.unwrap();
        store.init_if_missing().await.unwrap();
        let recovery = RecoveryCapabilityStore::default();
        let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle();
        let router = crate::build_router_with_recovery(
            SetupStore::connect(path).await.unwrap(),
            KEY.to_vec(),
            metrics,
            recovery.clone(),
        )
        .await
        .unwrap();
        Self {
            router,
            pool: store.pool().clone(),
            store,
            recovery,
            _dir: dir,
        }
    }

    /// A ready instance with `PEOPLE` in it.
    async fn ready(runtime_mode: &str, remote_auth_mode: &str) -> Self {
        let daemon = Self::fresh().await;
        daemon.set_setup_state(SetupState::Ready).await;
        daemon.set_mode(runtime_mode, remote_auth_mode).await;
        daemon.sql(PEOPLE).await;
        daemon
    }

    async fn behind_proxy() -> Self {
        let daemon = Self::ready("remote", "trusted_proxy").await;
        sqlx::query(
            "INSERT INTO trusted_proxy_settings (id, user_email_header, \
               trusted_proxy_cidrs_json, encrypted_shared_secret, created_at, updated_at) \
             VALUES (1, ?1, '[\"203.0.113.0/28\"]', ?2, 0, 0)",
        )
        .bind(EMAIL_HEADER)
        .bind(crate::crypto::encrypt(PROOF, &KEY).unwrap())
        .execute(&daemon.pool)
        .await
        .unwrap();
        daemon
    }

    async fn set_setup_state(&self, state: SetupState) {
        let mut setup = self.store.load().await.unwrap();
        setup.setup_state = state;
        self.store.save(&setup).await.unwrap();
    }

    async fn set_mode(&self, runtime_mode: &str, remote_auth_mode: &str) {
        sqlx::query(
            "INSERT INTO instance_preferences \
               (id, runtime_mode, remote_auth_mode, created_at, updated_at) \
             VALUES (1, ?1, ?2, 0, 0) ON CONFLICT (id) DO UPDATE SET \
               runtime_mode = excluded.runtime_mode, remote_auth_mode = excluded.remote_auth_mode",
        )
        .bind(runtime_mode)
        .bind(remote_auth_mode)
        .execute(&self.pool)
        .await
        .unwrap();
    }

    async fn sql(&self, statement: &'static str) {
        sqlx::query(statement).execute(&self.pool).await.unwrap();
    }

    async fn count(&self, query: &'static str) -> i64 {
        sqlx::query_scalar(query)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn sessions(&self) -> i64 {
        self.count("SELECT COUNT(*) FROM sessions").await
    }

    /// Someone's status and the subject they sign in as.
    async fn account(&self, id: &str) -> (String, String) {
        sqlx::query_as("SELECT status, oidc_subject FROM users WHERE id = ?1")
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    /// Sends a request that arrives from `peer`.
    async fn send(
        &self,
        method: &str,
        peer: &str,
        path: &str,
        headers: &[(&str, &str)],
        body: Value,
    ) -> (u16, Value) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut request = request.body(Body::from(body.to_string())).unwrap();
        let peer: IpAddr = peer.parse().unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(peer, 40000)));
        let response = self.router.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn local_login(&self, peer: &str, headers: &[(&str, &str)], body: Value) -> (u16, Value) {
        self.send("POST", peer, "/v1/auth/local/login", headers, body)
            .await
    }

    async fn proxy_login(&self, peer: &str, headers: &[(&str, &str)]) -> (u16, Value) {
        let path = "/v1/auth/trusted-proxy/login";
        self.send("POST", peer, path, headers, Value::Null).await
    }

    /// The proxy at `PROXY` says that `email` is there.
    async fn proxy_says(&self, email: &str) -> (u16, Value) {
        let headers = [
            ("x-oore-trusted-proxy-secret", PROOF),
            (EMAIL_HEADER, email),
        ];
        self.proxy_login(PROXY, &headers).await
    }

    /// The account that the session from a sign-in answer opens.
    async fn signed_in_as(&self, answer: &(u16, Value)) -> String {
        assert_eq!(answer.0, 200, "{}", answer.1);
        let bearer = format!("Bearer {}", answer.1["session_token"].as_str().unwrap());
        let headers = [("authorization", bearer.as_str())];
        let (status, me) = self
            .send("GET", HERE, "/v1/users/me", &headers, Value::Null)
            .await;
        assert_eq!(status, 200, "{me}");
        me["user"]["id"].as_str().unwrap().to_string()
    }
}

fn refused(answer: (u16, Value)) -> (u16, String) {
    let code = answer.1["code"].as_str().unwrap_or_default();
    (answer.0, code.to_string())
}

fn refusal(status: u16, code: &str) -> (u16, String) {
    (status, code.to_string())
}

#[tokio::test]
async fn a_proxy_sign_in_needs_a_listed_peer_the_shared_proof_and_an_identity() {
    let daemon = Daemon::behind_proxy().await;
    let proof = ("x-oore-trusted-proxy-secret", PROOF);
    let owner = (EMAIL_HEADER, "owner@example.com");

    // Everything right, sent from elsewhere: claiming to be the proxy in a
    // header does not help.
    for headers in [
        &[proof, owner][..],
        &[proof, owner, ("x-forwarded-for", PROXY)],
        &[proof, owner, ("x-forwarded-for", HERE)],
    ] {
        assert_eq!(
            refused(daemon.proxy_login(ELSEWHERE, headers).await),
            refusal(403, "trusted_proxy_peer_not_allowed")
        );
    }
    for (headers, code) in [
        (&[owner][..], "trusted_proxy_shared_secret_missing"),
        (
            &[owner, ("x-oore-trusted-proxy-secret", "the-shared-prooF")],
            "trusted_proxy_shared_secret_invalid",
        ),
        (&[proof], "trusted_proxy_identity_missing"),
        // The default header is not the one this instance was given.
        (
            &[proof, ("x-oore-user-email", "owner@example.com")],
            "trusted_proxy_identity_missing",
        ),
        (
            &[proof, (EMAIL_HEADER, "owner")],
            "trusted_proxy_identity_invalid",
        ),
    ] {
        // The loopback peer is always listed; it needs the rest too.
        for peer in [PROXY, HERE] {
            assert_eq!(
                refused(daemon.proxy_login(peer, headers).await),
                refusal(401, code)
            );
        }
    }
    assert_eq!(daemon.sessions().await, 0);

    let answer = daemon.proxy_says("owner@example.com").await;
    assert_eq!(daemon.signed_in_as(&answer).await, "own");
    // It is the proxy that must be listed, not the person's own machine.
    let through_proxy = [proof, owner, ("x-forwarded-for", ELSEWHERE)];
    let answer = daemon.proxy_login(HERE, &through_proxy).await;
    assert_eq!(daemon.signed_in_as(&answer).await, "own");

    // Without a stored proof nobody can show it, not even an empty one.
    daemon
        .sql("UPDATE trusted_proxy_settings SET encrypted_shared_secret = NULL")
        .await;
    assert_eq!(
        refused(daemon.proxy_says("owner@example.com").await),
        refusal(503, "trusted_proxy_config_invalid")
    );
}

#[tokio::test]
async fn a_proxy_signs_people_in_only_while_it_is_the_access_method() {
    let daemon = Daemon::behind_proxy().await;
    for (runtime_mode, remote_auth_mode) in [("local", "trusted_proxy"), ("remote", "oidc")] {
        daemon.set_mode(runtime_mode, remote_auth_mode).await;
        assert_eq!(
            refused(daemon.proxy_says("owner@example.com").await),
            refusal(403, "mode_restricted"),
            "{runtime_mode} {remote_auth_mode}"
        );
    }
    daemon.set_mode("remote", "trusted_proxy").await;
    daemon.set_setup_state(SetupState::OwnerCreated).await;
    assert_eq!(
        refused(daemon.proxy_says("owner@example.com").await),
        refusal(409, "setup_incomplete")
    );
    assert_eq!(daemon.sessions().await, 0);
}

#[tokio::test]
async fn a_proxy_identity_opens_only_an_account_that_someone_made_for_it() {
    let daemon = Daemon::behind_proxy().await;
    let people = daemon.count("SELECT COUNT(*) FROM users").await;
    for (email, code) in [
        ("stranger@example.com", "user_not_found"),
        ("off@example.com", "user_disabled"),
        ("bot@example.com", "user_not_found"),
    ] {
        assert_eq!(
            refused(daemon.proxy_says(email).await),
            refusal(403, code),
            "{email}"
        );
    }
    assert_eq!(daemon.sessions().await, 0);
    assert_eq!(
        daemon.count("SELECT COUNT(*) FROM users").await,
        people,
        "a refused sign-in makes no account"
    );
    assert_eq!(daemon.account("off").await.0, "disabled");

    // The invited person becomes active, with the role from the invitation.
    let first = daemon.proxy_says("ada@example.com").await;
    assert_eq!(daemon.signed_in_as(&first).await, "inv");
    assert_eq!(first.1["user"]["role"], "developer");
    assert_eq!(
        daemon.account("inv").await,
        ("active".into(), "trusted-proxy::ada@example.com".into())
    );
    let again = daemon.proxy_says("ADA@example.com").await;
    assert_eq!(daemon.signed_in_as(&again).await, "inv");

    // An account that was active before keeps the identity it has.
    let owner = daemon.proxy_says("owner@example.com").await;
    assert_eq!(daemon.signed_in_as(&owner).await, "own");
    assert_eq!(
        daemon.account("own").await.1,
        "local::owner@example.com".to_string()
    );
}

#[tokio::test]
async fn a_request_from_another_machine_cannot_claim_a_new_instance() {
    let daemon = Daemon::fresh().await;
    for (peer, headers) in [
        (ELSEWHERE, &[][..]),
        (ELSEWHERE, &[("x-forwarded-for", HERE)]),
        // A proxy on this machine passes on who asked.
        (HERE, &[("x-forwarded-for", "127.0.0.1, 198.51.100.9")]),
        (HERE, &[("cf-connecting-ip", ELSEWHERE)]),
        (HERE, &[("x-real-ip", ELSEWHERE)]),
        (HERE, &[("forwarded", "for=198.51.100.9;proto=https")]),
    ] {
        assert_eq!(
            refused(daemon.local_login(peer, headers, json!({})).await),
            refusal(403, "local_login_loopback_required"),
            "{peer} {headers:?}"
        );
    }
    let setup = daemon.store.load().await.unwrap();
    assert_eq!(setup.setup_state, SetupState::BootstrapPending);
    assert!(setup.owner.is_none());
    assert_eq!(daemon.count("SELECT COUNT(*) FROM users").await, 0);

    // The person at this machine still can.
    let answer = daemon.local_login(HERE, &[], json!({})).await;
    daemon.signed_in_as(&answer).await;
    assert_eq!(answer.1["user"]["role"], "owner");
}

#[tokio::test]
async fn setup_that_named_an_owner_is_finished_by_that_owners_first_local_sign_in() {
    let daemon = Daemon::fresh().await;
    let mut setup = daemon.store.load().await.unwrap();
    setup.setup_state = SetupState::OwnerCreated;
    setup.owner = Some(oore_contract::OwnerRecord {
        email: "Maya@example.com".into(),
        oidc_subject: Some("provider-7".into()),
        created_at: 5,
    });
    setup.setup_session = Some(SetupSessionRecord {
        hash: "session".into(),
        expires_at: i64::MAX,
    });
    daemon.store.save(&setup).await.unwrap();

    let answer = daemon.local_login(HERE, &[], json!({})).await;
    daemon.signed_in_as(&answer).await;
    assert_eq!(answer.1["user"]["email"], "maya@example.com");
    assert_eq!(answer.1["user"]["oidc_subject"], "provider-7");
    assert_eq!(answer.1["user"]["role"], "owner");
    let setup = daemon.store.load().await.unwrap();
    assert_eq!(setup.setup_state, SetupState::Ready);
    assert!(setup.setup_session.is_none(), "the setup session is over");
}

#[tokio::test]
async fn a_local_sign_in_opens_only_an_active_persons_account() {
    let daemon = Daemon::ready("local", "oidc").await;
    // One person is active: there is nothing to choose.
    let only = daemon.local_login(HERE, &[], json!({})).await;
    assert_eq!(daemon.signed_in_as(&only).await, "own");

    let before = daemon.sessions().await;
    for email in [
        "stranger@example.com",
        "ada@example.com",
        "off@example.com",
        "bot@example.com",
    ] {
        let body = json!({ "email": email });
        assert_eq!(
            refused(daemon.local_login(HERE, &[], body).await),
            refusal(403, "user_not_found"),
            "{email}"
        );
    }
    assert_eq!(daemon.account("inv").await.0, "invited");

    daemon
        .sql("UPDATE users SET status = 'active' WHERE id = 'inv'")
        .await;
    assert_eq!(
        refused(daemon.local_login(HERE, &[], json!({})).await),
        refusal(400, "email_required")
    );
    assert_eq!(daemon.sessions().await, before);
    let body = json!({ "email": " ADA@example.com " });
    let ada = daemon.local_login(HERE, &[], body).await;
    assert_eq!(daemon.signed_in_as(&ada).await, "inv");
}

#[tokio::test]
async fn with_external_access_on_a_local_sign_in_needs_an_unused_recovery_link() {
    let daemon = Daemon::ready("remote", "oidc").await;
    let mint = async |id: &str, email: &str| {
        let minted = daemon.recovery.mint(id.into(), email.into(), 300).await;
        minted.unwrap().0
    };
    let link = mint("own", "owner@example.com").await;

    // The other keys to Oore are not recovery links.
    let session = crate::session::SessionStore::new(daemon.pool.clone())
        .create_session("own", 3600)
        .await
        .unwrap()
        .0;
    let unknown = format!("oore_recovery_{}", "0".repeat(64));
    for (body, code) in [
        (json!({}), "local_recovery_capability_required"),
        (
            json!({ "email": "owner@example.com", "recovery_capability": "  " }),
            "local_recovery_capability_required",
        ),
        (
            json!({ "recovery_capability": session }),
            "local_recovery_capability_invalid",
        ),
        (
            json!({ "recovery_capability": unknown }),
            "local_recovery_capability_invalid",
        ),
    ] {
        assert_eq!(
            refused(daemon.local_login(HERE, &[], body).await),
            refusal(403, code)
        );
    }
    // Nor is a link a key to the API.
    let bearer = format!("Bearer {link}");
    let headers = [("authorization", bearer.as_str())];
    let (status, _) = daemon
        .send("GET", HERE, "/v1/users/me", &headers, Value::Null)
        .await;
    assert_eq!(status, 401);

    // The link opens the account it was made for, once.
    let with_link = json!({ "recovery_capability": link });
    let answer = daemon.local_login(HERE, &[], with_link.clone()).await;
    assert_eq!(daemon.signed_in_as(&answer).await, "own");
    assert_eq!(
        refused(daemon.local_login(HERE, &[], with_link).await),
        refusal(403, "local_recovery_capability_invalid")
    );

    // Asking for someone else's account with it fails, and uses it up.
    let link = mint("own", "owner@example.com").await;
    let body = json!({ "email": "off@example.com", "recovery_capability": link });
    assert_eq!(
        refused(daemon.local_login(HERE, &[], body).await),
        refusal(403, "local_recovery_account_mismatch")
    );
    let body = json!({ "recovery_capability": link });
    assert_eq!(
        refused(daemon.local_login(HERE, &[], body).await),
        refusal(403, "local_recovery_capability_invalid")
    );

    // An account disabled after its link was made stays closed.
    let link = mint("off", "off@example.com").await;
    let body = json!({ "recovery_capability": link });
    let sessions = daemon.sessions().await;
    assert_eq!(
        refused(daemon.local_login(HERE, &[], body).await),
        refusal(403, "user_not_found")
    );
    assert_eq!(daemon.sessions().await, sessions);

    // Every attempt is on record: seven refused links and one that worked.
    let audited = |action: &'static str| {
        sqlx::query_scalar::<_, String>("SELECT details FROM audit_logs WHERE action = ?1")
            .bind(action)
            .fetch_all(&daemon.pool)
    };
    let failed = audited("local_recovery_login_failed").await.unwrap();
    assert_eq!(failed.len(), 7, "{failed:?}");
    let succeeded = audited("local_recovery_login_succeeded").await.unwrap();
    assert_eq!(succeeded.len(), 1);
    assert!(succeeded[0].contains(r#""forwarding_metadata_present":false"#));

    // A sign-in that came through a proxy says so in the record.
    for header in [
        "forwarded",
        "x-forwarded-for",
        "cf-connecting-ip",
        "x-real-ip",
    ] {
        daemon.sql("DELETE FROM audit_logs").await;
        daemon.local_login(HERE, &[(header, HERE)], json!({})).await;
        let failed = audited("local_recovery_login_failed").await.unwrap();
        assert!(
            failed[0].contains(r#""forwarding_metadata_present":true"#),
            "{header}"
        );
    }
}

#[tokio::test]
async fn with_external_access_on_a_local_sign_in_does_not_finish_setup() {
    let daemon = Daemon::fresh().await;
    daemon.set_mode("remote", "oidc").await;
    assert_eq!(
        refused(daemon.local_login(HERE, &[], json!({})).await),
        refusal(403, "mode_restricted")
    );
    let setup = daemon.store.load().await.unwrap();
    assert_eq!(setup.setup_state, SetupState::BootstrapPending);
    assert_eq!(daemon.count("SELECT COUNT(*) FROM users").await, 0);
}

const CLIENT_ID: &str = "oore-client";
const CLIENT_SECRET: &str = "oore-client-secret";
const REDIRECT: &str = "http://127.0.0.1:4173/auth/callback";

/// What the provider hands out for one code.
struct Grant {
    challenge: String,
    redirect_uri: String,
    id_token: String,
}

/// An identity provider on this machine. It refuses a code that is used
/// again, or with another PKCE verifier, redirect or client secret, as real
/// ones do.
#[derive(Clone)]
struct Provider {
    issuer: String,
    grants: Arc<Mutex<HashMap<String, Grant>>>,
}

impl Provider {
    async fn start() -> Self {
        let grants = Arc::new(Mutex::new(HashMap::new()));
        let key = EncodingKey::from_rsa_pem(oore_fakes::keys::GITHUB_APP_PRIVATE.as_bytes());
        let mut jwk =
            jsonwebtoken::jwk::Jwk::from_encoding_key(&key.unwrap(), Algorithm::RS256).unwrap();
        jwk.common.key_id = Some("key-1".into());
        let keys = json!({ "keys": [jwk] });
        let app = Router::new()
            .route(
                "/.well-known/openid-configuration",
                get(async |headers: HeaderMap| {
                    let issuer = format!("http://{}", headers["host"].to_str().unwrap());
                    axum::Json(json!({
                        "issuer": issuer,
                        "authorization_endpoint": format!("{issuer}/authorize"),
                        "token_endpoint": format!("{issuer}/token"),
                        "jwks_uri": format!("{issuer}/jwks"),
                        "response_types_supported": ["code"],
                        "subject_types_supported": ["public"],
                        "id_token_signing_alg_values_supported": ["RS256"],
                    }))
                }),
            )
            .route("/jwks", get(async move || axum::Json(keys)))
            .route("/token", post(Self::token))
            .with_state(Arc::clone(&grants));
        let port = test_db::serve(app).await;
        Self {
            issuer: format!("http://127.0.0.1:{port}"),
            grants,
        }
    }

    async fn token(
        State(grants): State<Arc<Mutex<HashMap<String, Grant>>>>,
        headers: HeaderMap,
        Form(form): Form<HashMap<String, String>>,
    ) -> (StatusCode, axum::Json<Value>) {
        let grant = grants.lock().unwrap().remove(&form["code"]);
        let client = STANDARD.encode(format!("{CLIENT_ID}:{CLIENT_SECRET}"));
        let verifier = form.get("code_verifier").map_or("", String::as_str);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier));
        match grant {
            Some(grant)
                if grant.challenge == challenge
                    && grant.redirect_uri == form["redirect_uri"]
                    && headers["authorization"] == format!("Basic {client}") =>
            {
                let answer = json!({
                    "access_token": "access",
                    "token_type": "Bearer",
                    "id_token": grant.id_token,
                });
                (StatusCode::OK, axum::Json(answer))
            }
            _ => (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({ "error": "invalid_grant" })),
            ),
        }
    }

    /// Someone signed in at the provider: the code it sends back, for an ID
    /// token with `claims` over the right ones.
    fn approve(&self, start: &Started, claims: Value) -> String {
        self.approve_with(start, claims, sign)
    }

    fn approve_with(
        &self,
        start: &Started,
        claims: Value,
        sign: impl Fn(&Value) -> String,
    ) -> String {
        let now = crate::util::now_unix();
        let mut token = json!({
            "iss": self.issuer,
            "aud": CLIENT_ID,
            "iat": now,
            "exp": now + 3600,
            "nonce": start.query["nonce"],
            "sub": "ada-subject",
            "email": "ada@example.com",
            "email_verified": true,
        });
        for (name, value) in claims.as_object().unwrap() {
            token[name] = value.clone();
        }
        // A null means that the provider leaves the claim out.
        token.as_object_mut().unwrap().retain(|_, v| !v.is_null());
        let code = uuid::Uuid::new_v4().to_string();
        self.grants.lock().unwrap().insert(
            code.clone(),
            Grant {
                challenge: start.query["code_challenge"].clone(),
                redirect_uri: start.query["redirect_uri"].clone(),
                id_token: sign(&token),
            },
        );
        code
    }
}

fn sign_with(key: &str, claims: &Value) -> String {
    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some("key-1".into());
    let key = EncodingKey::from_rsa_pem(key.as_bytes()).unwrap();
    jsonwebtoken::encode(&header, claims, &key).unwrap()
}

fn sign(claims: &Value) -> String {
    sign_with(oore_fakes::keys::GITHUB_APP_PRIVATE, claims)
}

/// A sign-in that was started: its `state`, and what the browser takes to
/// the provider.
struct Started {
    state: String,
    query: HashMap<String, String>,
}

impl Started {
    fn from(answer: &(u16, Value)) -> Self {
        assert_eq!(answer.0, 200, "{}", answer.1);
        let url = answer.1["authorization_url"].as_str().unwrap();
        let query: HashMap<String, String> = url::Url::parse(url)
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect();
        assert_eq!(query["state"], answer.1["state"]);
        Self {
            state: query["state"].clone(),
            query,
        }
    }
}

impl Daemon {
    /// A ready instance that signs people in with `provider`.
    async fn with_provider(provider: &Provider) -> Self {
        let daemon = Self::ready("remote", "oidc").await;
        daemon.set_provider(provider).await;
        daemon
    }

    async fn set_provider(&self, provider: &Provider) {
        let mut setup = self.store.load().await.unwrap();
        let issuer = &provider.issuer;
        setup.oidc_config = Some(OidcConfigRecord {
            issuer_url: issuer.clone(),
            client_id: CLIENT_ID.into(),
            has_client_secret: true,
            authorization_endpoint: format!("{issuer}/authorize"),
            token_endpoint: format!("{issuer}/token"),
            userinfo_endpoint: None,
            jwks_uri: format!("{issuer}/jwks"),
            configured_at: 1,
        });
        setup.oidc_secret = Some(OidcSecretRecord {
            encrypted_client_secret: crate::crypto::encrypt(CLIENT_SECRET, &KEY).unwrap(),
            stored_at: 1,
        });
        self.store.save(&setup).await.unwrap();
    }

    async fn oidc_start_from(&self, peer: &str) -> (u16, Value) {
        let path = format!(
            "/v1/auth/oidc/start?redirect_uri={}",
            urlencoding::encode(REDIRECT)
        );
        self.send("GET", peer, &path, &[], Value::Null).await
    }

    async fn oidc_start(&self) -> Started {
        Started::from(&self.oidc_start_from(ELSEWHERE).await)
    }

    async fn oidc_callback(&self, state: &str, code: &str) -> (u16, Value) {
        let body = json!({ "state": state, "code": code });
        self.send("POST", ELSEWHERE, "/v1/auth/oidc/callback", &[], body)
            .await
    }

    /// A whole sign-in by someone the provider describes with `claims`.
    async fn oidc_sign_in(&self, provider: &Provider, claims: Value) -> (u16, Value) {
        let start = self.oidc_start().await;
        let code = provider.approve(&start, claims);
        self.oidc_callback(&start.state, &code).await
    }
}

#[tokio::test]
async fn an_invitation_is_linked_once_to_whoever_the_provider_vouches_for() {
    let provider = Provider::start().await;
    let daemon = Daemon::with_provider(&provider).await;

    let first = daemon.oidc_sign_in(&provider, json!({})).await;
    assert_eq!(daemon.signed_in_as(&first).await, "inv");
    assert_eq!(first.1["user"]["role"], "developer");
    assert_eq!(
        daemon.account("inv").await,
        ("active".into(), "ada-subject".into())
    );

    // From here on the subject says who it is, whatever happened to the email.
    let renamed = json!({ "email": "ada@new.example", "email_verified": false });
    let again = daemon.oidc_sign_in(&provider, renamed).await;
    assert_eq!(daemon.signed_in_as(&again).await, "inv");

    // The same email under another subject is somebody else.
    let sessions = daemon.sessions().await;
    let other = json!({ "sub": "someone-else" });
    assert_eq!(
        refused(daemon.oidc_sign_in(&provider, other).await),
        refusal(403, "user_not_found")
    );
    assert_eq!(daemon.sessions().await, sessions);
    assert_eq!(daemon.account("inv").await.1, "ada-subject");
}

#[tokio::test]
async fn the_provider_signs_in_nobody_whom_oore_does_not_expect() {
    let provider = Provider::start().await;
    let daemon = Daemon::with_provider(&provider).await;
    let people = daemon.count("SELECT COUNT(*) FROM users").await;
    for (claims, status, code) in [
        // Nobody invited them.
        (
            json!({ "email": "stranger@example.com" }),
            403,
            "user_not_found",
        ),
        // Anyone can type an invited email in at some providers.
        (json!({ "email_verified": false }), 403, "unverified_email"),
        (json!({ "email_verified": null }), 403, "unverified_email"),
        (json!({ "email": null }), 502, "missing_email"),
        // Disabled, whether matched by subject or by email.
        (
            json!({ "sub": "off-subject", "email": "off@example.com" }),
            403,
            "user_not_found",
        ),
        (json!({ "email": "off@example.com" }), 403, "user_not_found"),
        // A service account is not a person.
        (
            json!({ "sub": "bot-subject", "email": "bot@example.com" }),
            403,
            "user_not_found",
        ),
    ] {
        assert_eq!(
            refused(daemon.oidc_sign_in(&provider, claims.clone()).await),
            refusal(status, code),
            "{claims}"
        );
    }
    assert_eq!(daemon.sessions().await, 0);
    assert_eq!(daemon.count("SELECT COUNT(*) FROM users").await, people);
    assert_eq!(
        daemon.account("inv").await,
        ("invited".into(), "invited:1".into())
    );
    assert_eq!(
        daemon.account("off").await,
        ("disabled".into(), "off-subject".into())
    );
}

#[tokio::test]
async fn a_sign_in_works_once_and_only_with_the_state_it_was_started_with() {
    let provider = Provider::start().await;
    let daemon = Daemon::with_provider(&provider).await;

    let start = daemon.oidc_start().await;
    let code = provider.approve(&start, json!({}));
    assert_eq!(
        refused(daemon.oidc_callback("not-a-state", &code).await),
        refusal(400, "invalid_state")
    );
    let answer = daemon.oidc_callback(&start.state, &code).await;
    assert_eq!(daemon.signed_in_as(&answer).await, "inv");
    // Even with a new code from the provider, the state is used up.
    let code = provider.approve(&start, json!({}));
    assert_eq!(
        refused(daemon.oidc_callback(&start.state, &code).await),
        refusal(400, "invalid_state")
    );

    // A code from one sign-in does not finish another: the verifier differs.
    let theirs = daemon.oidc_start().await;
    let mine = daemon.oidc_start().await;
    let code = provider.approve(&theirs, json!({}));
    assert_eq!(
        refused(daemon.oidc_callback(&mine.state, &code).await),
        refusal(502, "token_exchange_error")
    );

    // Switching to another access method ends the sign-ins under way.
    let start = daemon.oidc_start().await;
    let code = provider.approve(&start, json!({}));
    daemon.set_mode("remote", "trusted_proxy").await;
    assert_eq!(
        refused(daemon.oidc_callback(&start.state, &code).await),
        refusal(403, "mode_restricted")
    );
    assert_eq!(
        refused(daemon.oidc_start_from(ELSEWHERE).await),
        refusal(403, "mode_restricted")
    );
    assert_eq!(daemon.sessions().await, 1);
}

#[tokio::test]
async fn an_id_token_that_the_provider_did_not_make_for_this_sign_in_is_refused() {
    let provider = Provider::start().await;
    let daemon = Daemon::with_provider(&provider).await;
    let expired = crate::util::now_unix() - 3600;
    for claims in [
        json!({ "aud": "another-client" }),
        json!({ "iss": "http://127.0.0.1:1" }),
        json!({ "exp": expired }),
        json!({ "nonce": "from-another-sign-in" }),
        json!({ "nonce": null }),
    ] {
        assert_eq!(
            refused(daemon.oidc_sign_in(&provider, claims.clone()).await),
            refusal(502, "id_token_verification_error"),
            "{claims}"
        );
    }

    let unsigned = |claims: &Value| {
        let part = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
        format!("{}.{}.", part(&json!({ "alg": "none" })), part(claims))
    };
    let another_key =
        |claims: &Value| sign_with(oore_fakes::keys::GOOGLE_SERVICE_ACCOUNT_PRIVATE, claims);
    // The signature of one token on the claims of another.
    let edited = |claims: &Value| {
        let mut before = claims.clone();
        before["email"] = json!("stranger@example.com");
        let (before, after) = (sign(&before), sign(claims));
        let signature = before.rsplit('.').next().unwrap();
        format!("{}.{signature}", after.rsplit_once('.').unwrap().0)
    };
    for (name, forge) in [
        ("unsigned", unsigned as fn(&Value) -> String),
        ("another key", another_key),
        ("edited", edited),
    ] {
        let start = daemon.oidc_start().await;
        let code = provider.approve_with(&start, json!({}), forge);
        assert_eq!(
            refused(daemon.oidc_callback(&start.state, &code).await),
            refusal(502, "id_token_verification_error"),
            "{name}"
        );
    }
    assert_eq!(daemon.sessions().await, 0);
    assert_eq!(daemon.account("inv").await.0, "invited");
}

#[tokio::test]
async fn one_caller_cannot_use_up_the_sign_ins_of_everyone() {
    let provider = Provider::start().await;
    let daemon = Daemon::with_provider(&provider).await;
    // With no provider to reach, a start still counts, and holds no place.
    let mut setup = daemon.store.load().await.unwrap();
    setup.oidc_config.as_mut().unwrap().issuer_url = "not a url".into();
    daemon.store.save(&setup).await.unwrap();
    for _ in 0..20 {
        assert_eq!(
            refused(daemon.oidc_start_from(ELSEWHERE).await),
            refusal(500, "oidc_config_error")
        );
    }
    daemon.set_provider(&provider).await;
    assert_eq!(
        refused(daemon.oidc_start_from(ELSEWHERE).await),
        refusal(429, "oidc_start_rate_limited")
    );
    assert_eq!(daemon.oidc_start_from(PROXY).await.0, 200);
}

#[tokio::test]
async fn the_owner_of_a_new_instance_is_whoever_finishes_the_sign_in_setup_started() {
    let provider = Provider::start().await;
    let daemon = Daemon::fresh().await;
    daemon.set_mode("remote", "oidc").await;
    daemon.set_provider(&provider).await;
    let mut setup = daemon.store.load().await.unwrap();
    setup.setup_state = SetupState::IdpConfigured;
    setup.setup_session = Some(SetupSessionRecord {
        hash: crate::token::hash_token("setup-session"),
        expires_at: crate::util::now_unix() + 1800,
    });
    daemon.store.save(&setup).await.unwrap();

    let start = async |bearer: &str| {
        let path = "/v1/setup/owner/start-oidc";
        let headers = [("authorization", bearer)];
        let body = json!({ "redirect_uri": REDIRECT });
        daemon.send("POST", ELSEWHERE, path, &headers, body).await
    };
    let verify = async |state: &str, code: &str| {
        let path = "/v1/setup/owner/verify-oidc";
        let body = json!({ "state": state, "code": code });
        daemon.send("POST", ELSEWHERE, path, &[], body).await
    };
    assert_eq!(
        refused(start("Bearer another-session").await),
        refusal(401, "invalid_session")
    );

    // The provider changed while someone was signing in with the old one.
    let stale = Started::from(&start("Bearer setup-session").await);
    let code = provider.approve(&stale, json!({}));
    let mut setup = daemon.store.load().await.unwrap();
    setup.oidc_config.as_mut().unwrap().configured_at = 2;
    daemon.store.save(&setup).await.unwrap();
    assert_eq!(
        refused(verify(&stale.state, &code).await),
        refusal(409, "stale_oidc_setup")
    );
    // A sign-in for setup does not open a session.
    let setup_only = Started::from(&start("Bearer setup-session").await);
    let code = provider.approve(&setup_only, json!({}));
    assert_eq!(
        refused(daemon.oidc_callback(&setup_only.state, &code).await),
        refusal(400, "invalid_state")
    );
    assert!(daemon.store.load().await.unwrap().owner.is_none());

    let started = Started::from(&start("Bearer setup-session").await);
    let late = Started::from(&start("Bearer setup-session").await);
    let code = provider.approve(&started, json!({}));
    let (status, answer) = verify(&started.state, &code).await;
    assert_eq!(status, 200, "{answer}");
    let owner = daemon.store.load().await.unwrap().owner.unwrap();
    assert_eq!(owner.email, "ada@example.com");
    assert_eq!(owner.oidc_subject.as_deref(), Some("ada-subject"));

    // Nobody who started before then takes the owner's place.
    let code = provider.approve(&late, json!({ "sub": "late", "email": "late@example.com" }));
    assert_eq!(
        refused(verify(&late.state, &code).await),
        refusal(400, "invalid_state")
    );
    let owner = daemon.store.load().await.unwrap().owner.unwrap();
    assert_eq!(owner.email, "ada@example.com");
}

/// Two accounts whose emails differ only by letter case, which older
/// releases let an invitation make.
const TWINS: &str = "INSERT INTO users \
     (id, email, oidc_subject, role, status, kind, created_at, updated_at) VALUES \
     ('tw1', 'Twin@example.com', 'trusted-proxy::Twin@example.com', 'developer', 'active', 'person', 5, 0), \
     ('tw2', 'twin@example.com', 'trusted-proxy::twin@example.com', 'admin', 'active', 'person', 6, 0), \
     ('tw3', 'TWIN@example.com', 'trusted-proxy::TWIN@example.com', 'developer', 'active', 'person', 4, 0)";

#[tokio::test]
async fn emails_that_differ_only_by_letter_case_open_the_account_made_first() {
    let daemon = Daemon::behind_proxy().await;
    daemon.sql(TWINS).await;
    // Oore reads what the proxy says in lower case, so the spelling cannot
    // choose. The first account is the one such a sign-in always opened: a
    // later twin with another role must not take its place.
    for said in ["twin@example.com", "Twin@example.com", "TWIN@example.com"] {
        let answer = daemon.proxy_says(said).await;
        assert_eq!(daemon.signed_in_as(&answer).await, "tw1", "{said}");
    }

    // A disabled first account keeps the address closed.
    daemon
        .sql("UPDATE users SET status = 'disabled' WHERE id = 'tw1'")
        .await;
    assert_eq!(
        refused(daemon.proxy_says("twin@example.com").await),
        refusal(403, "user_disabled")
    );
}

#[tokio::test]
async fn setup_makes_an_owner_of_the_account_that_has_the_email_in_any_letter_case() {
    let daemon = Daemon::behind_proxy().await;
    let people = daemon.count("SELECT COUNT(*) FROM users").await;
    // Ada was invited as `Ada@example.com`.
    let id = crate::store::upsert_owner(&daemon.pool, "ada@example.com", "subject-1", 9)
        .await
        .unwrap();
    assert_eq!(id, "inv");
    assert_eq!(daemon.count("SELECT COUNT(*) FROM users").await, people);
    assert_eq!(
        daemon.account("inv").await,
        ("active".into(), "subject-1".into())
    );

    daemon.sql(TWINS).await;
    let id = crate::store::upsert_owner(&daemon.pool, "twin@example.com", "subject-2", 9)
        .await
        .unwrap();
    assert_eq!(id, "tw2");
    let id = crate::store::upsert_owner(&daemon.pool, "tWiN@example.com", "subject-3", 9)
        .await
        .unwrap();
    assert_eq!(id, "tw1");
    assert_eq!(daemon.count("SELECT COUNT(*) FROM users").await, people + 3);

    // Someone new still gets an account.
    let id = crate::store::upsert_owner(&daemon.pool, "new@example.com", "subject-4", 9)
        .await
        .unwrap();
    let role: String = sqlx::query_scalar("SELECT role FROM users WHERE id = ?1")
        .bind(id)
        .fetch_one(&daemon.pool)
        .await
        .unwrap();
    assert_eq!(role, "owner");
}
