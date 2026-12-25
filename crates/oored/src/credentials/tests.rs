use super::*;
use crate::crypto;

const KEY: [u8; 32] = [7u8; 32];
const ACCOUNT: &str = r#"{"type":"service_account","client_email":"ci@acme.iam.gserviceaccount.com","private_key":"k","token_uri":"https://oauth2.googleapis.com/token"}"#;

async fn exec(pool: &SqlitePool, sql: &str) {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
        .execute(pool)
        .await
        .unwrap();
}

async fn secret(pool: &SqlitePool, id: &str, scope: &str, project: Option<&str>, name: &str) {
    sqlx::query(
        "INSERT INTO secrets (id, scope, project_id, name, value_encrypted, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, 0, 0)",
    )
    .bind(id)
    .bind(scope)
    .bind(project)
    .bind(name)
    .bind(crypto::encrypt(ACCOUNT, &KEY).unwrap())
    .execute(pool)
    .await
    .unwrap();
}

/// Two apps connected with the organization's `PLAY` account: Coin with
/// Google Play and Firebase, Kite with Firebase alone.
async fn pool() -> SqlitePool {
    let pool = crate::store::test_db::pool_with_sql(&[
        "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
         VALUES ('u1', 'owner@example.com', 'sub', 'owner', 0, 0)",
        "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
         VALUES ('p1', 'Coin', 'u1', 0, 0), ('p2', 'Kite', 'u1', 0, 0)",
        "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
         VALUES ('pl1', 'p1', 'Release', 0, 0)",
        "INSERT INTO project_store_connections \
           (id, project_id, store, service_account_secret, created_at, updated_at) \
         VALUES ('c1', 'p1', 'google_play', 'PLAY', 0, 0)",
        "INSERT INTO project_firebase (project_id, service_account_secret, created_at, updated_at) \
         VALUES ('p1', 'PLAY', 0, 0), ('p2', 'PLAY', 0, 0)",
        "INSERT INTO pipeline_publish_targets \
           (id, pipeline_id, store, enabled, config, created_at, updated_at) \
         VALUES ('t1', 'pl1', 'google_play', 1, '{\"service_account_secret\":\"\"}', 0, 0)",
    ])
    .await;
    secret(&pool, "s-org", "instance", None, "PLAY").await;
    pool
}

async fn needed(pool: &SqlitePool, scope: SecretScope, project: Option<&str>) -> Vec<String> {
    needs_secret(pool, scope, project, None, "PLAY")
        .await
        .unwrap()
        .iter()
        .map(name_use)
        .collect()
}

#[tokio::test]
async fn connections_count_as_uses_of_a_google_account() {
    let pool = pool().await;
    // The pipeline follows the app's connection, which already stands for it.
    assert_eq!(
        needed(&pool, SecretScope::Instance, None).await,
        [
            "Google Play of Coin",
            "Firebase of Coin",
            "Firebase of Kite"
        ]
    );

    // Coin's own account wins there. Taking it away again breaks nothing,
    // because the organization's steps back in.
    secret(&pool, "s-coin", "project", Some("p1"), "PLAY").await;
    assert_eq!(
        needed(&pool, SecretScope::Instance, None).await,
        ["Firebase of Kite"]
    );
    assert!(
        needed(&pool, SecretScope::Project, Some("p1"))
            .await
            .is_empty()
    );

    exec(&pool, "DELETE FROM secrets WHERE id = 's-org'").await;
    assert_eq!(
        needed(&pool, SecretScope::Project, Some("p1")).await,
        ["Google Play of Coin", "Firebase of Coin"]
    );
}

#[tokio::test]
async fn an_app_can_be_deleted_with_its_keys_and_signing() {
    let pool = pool().await;
    for sql in [
        "INSERT INTO app_store_connect_keys \
           (id, name, key_id, issuer_id, private_key_encrypted, project_id, created_at, updated_at) \
         VALUES ('k1', 'Coin key', 'KEY', 'issuer', 'x', 'p1', 0, 0)",
        "INSERT INTO project_store_connections \
           (id, project_id, store, app_store_connect_key_id, created_at, updated_at) \
         VALUES ('c2', 'p1', 'app_store', 'k1', 0, 0)",
        "INSERT INTO project_signing_identities \
           (id, project_id, name, kind, material_encrypted, created_at, updated_at) \
         VALUES ('i1', 'p1', 'upload', 'android_keystore', 'x', 0, 0), \
                ('i2', 'p1', 'store', 'ios_distribution', 'x', 0, 0)",
        "INSERT INTO pipeline_android_signing_profiles \
           (id, pipeline_id, build_type, enabled, identity_id, created_at, updated_at) \
         VALUES ('a1', 'pl1', 'release', 1, 'i1', 0, 0)",
        "INSERT INTO pipeline_ios_signing_settings \
           (id, pipeline_id, enabled, identity_id, shared_api_key_id, created_at, updated_at) \
         VALUES ('s1', 'pl1', 1, 'i2', 'k1', 0, 0)",
        "INSERT INTO pipeline_workflow_settings \
           (pipeline_id, workflow, android_identity_id, updated_at) VALUES ('pl1', 'w', 'i1', 0)",
    ] {
        exec(&pool, sql).await;
    }
    let mut transaction = pool.begin().await.unwrap();
    release_all_of_project(&mut transaction, "p1")
        .await
        .unwrap();
    sqlx::query("DELETE FROM projects WHERE id = 'p1'")
        .execute(&mut *transaction)
        .await
        .unwrap();
    transaction.commit().await.unwrap();
    let left: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM app_store_connect_keys) \
              + (SELECT COUNT(*) FROM project_signing_identities)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn a_google_key_is_told_from_a_plain_secret() {
    let place = |value: &str| SecretPlace {
        id: "s".into(),
        name: "PLAY".into(),
        scope: Scope::Instance,
        project_id: None,
        pipeline_id: None,
        pipeline_name: None,
        value_encrypted: crypto::encrypt(value, &KEY).unwrap(),
        created_at: 0,
        updated_at: 0,
    };
    assert_eq!(
        account_email(&place(ACCOUNT), &KEY).as_deref(),
        Some("ci@acme.iam.gserviceaccount.com")
    );
    assert_eq!(account_email(&place("sntrys_token"), &KEY), None);
    assert_eq!(account_email(&place(r#"{"some":"json"}"#), &KEY), None);
    // Encrypted with another key: listed, not an error.
    assert_eq!(account_email(&place(ACCOUNT), &[1u8; 32]), None);
}

/// Deleting something in use on purpose takes it from what uses it.
#[tokio::test]
async fn a_forced_delete_stops_what_signed_with_it() {
    let pool = pool().await;
    for sql in [
        "INSERT INTO project_signing_identities \
           (id, project_id, name, kind, material_encrypted, created_at, updated_at) \
         VALUES ('i1', 'p1', 'upload', 'android_keystore', 'x', 0, 0)",
        "INSERT INTO pipeline_android_signing_profiles \
           (id, pipeline_id, build_type, enabled, identity_id, keystore_encrypted, created_at, updated_at) \
         VALUES ('a1', 'pl1', 'release', 1, 'i1', 'old copy', 0, 0)",
        "INSERT INTO app_store_connect_keys \
           (id, name, key_id, issuer_id, private_key_encrypted, created_at, updated_at) \
         VALUES ('k1', 'Team', 'KEY', 'issuer', 'x', 0, 0)",
        "INSERT INTO project_store_connections \
           (id, project_id, store, app_store_connect_key_id, created_at, updated_at) \
         VALUES ('c2', 'p2', 'app_store', 'k1', 0, 0)",
        "INSERT INTO pipeline_ios_signing_settings \
           (id, pipeline_id, enabled, mode, shared_api_key_id, created_at, updated_at) \
         VALUES ('s1', 'pl1', 1, 'api', 'k1', 0, 0)",
    ] {
        exec(&pool, sql).await;
    }

    use crate::app_store_connect_keys::{credentials as keys, delete_key};
    use crate::signing_identities::remove_identity;
    let used: Vec<String> = keys(&pool, None).await.unwrap()[0]
        .used_by
        .iter()
        .map(name_use)
        .collect();
    assert_eq!(
        used,
        ["the pipeline Release of Coin", "the App Store of Kite"]
    );
    // An app is told only of its own uses.
    assert_eq!(keys(&pool, Some("p2")).await.unwrap()[0].used_by.len(), 1);

    assert!(delete_key(&pool, "k1", false).await.is_err());
    assert!(remove_identity(&pool, "i1", false).await.is_err());
    delete_key(&pool, "k1", true).await.unwrap();
    remove_identity(&pool, "i1", true).await.unwrap();

    let after: (i64, i64, Option<String>, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM project_store_connections WHERE store = 'app_store'), \
                a.enabled, a.keystore_encrypted, i.enabled \
         FROM pipeline_android_signing_profiles a, pipeline_ios_signing_settings i",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(after, (0, 0, None, 0));
}

#[tokio::test]
async fn an_app_key_is_used_by_that_app_only() {
    let pool = pool().await;
    exec(
        &pool,
        "INSERT INTO app_store_connect_keys \
           (id, name, key_id, issuer_id, private_key_encrypted, project_id, created_at, updated_at) \
         VALUES ('k1', 'Coin', 'KEY', 'issuer', 'x', 'p1', 0, 0), \
                ('k2', 'Team', 'KEY2', 'issuer', 'x', NULL, 0, 0)",
    )
    .await;
    use crate::app_store_connect_keys::{credentials as keys, usable_in_project};
    let names = |list: Vec<Credential>| list.into_iter().map(|key| key.name).collect::<Vec<_>>();
    assert_eq!(
        names(keys(&pool, Some("p1")).await.unwrap()),
        ["Coin", "Team"]
    );
    assert_eq!(names(keys(&pool, Some("p2")).await.unwrap()), ["Team"]);
    assert_eq!(names(keys(&pool, None).await.unwrap()), ["Team"]);
    assert!(usable_in_project(&pool, "k1", "p1").await.unwrap());
    assert!(!usable_in_project(&pool, "k1", "p2").await.unwrap());
}
