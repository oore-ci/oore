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

async fn stored(pool: &SqlitePool, id: &str) -> Stored {
    manage::find(pool, id).await.unwrap().unwrap().0
}

/// What keeps a credential from being deleted, in words.
async fn needed(pool: &SqlitePool, id: &str) -> Vec<String> {
    let stored = stored(pool, id).await;
    let uses = manage::uses_of(pool, &stored).await.unwrap();
    uses.iter().map(name_use).collect()
}

async fn text(pool: &SqlitePool, sql: &str) -> Option<String> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn rename(
    pool: &SqlitePool,
    id: &str,
    name: &str,
    owner: manage::Owner,
) -> Result<(), String> {
    let Stored::Secret {
        id,
        name: old,
        target,
    } = stored(pool, id).await
    else {
        panic!("not a secret");
    };
    manage::change_secret(pool, (&id, &old, &target), name, &owner, "u1")
        .await
        .map_err(|(_, Json(error))| error.code)
}

#[tokio::test]
async fn connections_count_as_uses_of_a_google_account() {
    let pool = pool().await;
    // The pipeline follows the app's connection, which already stands for it.
    assert_eq!(
        needed(&pool, "s-org").await,
        [
            "Google Play of Coin",
            "Firebase of Coin",
            "Firebase of Kite"
        ]
    );

    // Coin's own account wins there. Taking it away again breaks nothing,
    // because the organization's steps back in.
    secret(&pool, "s-coin", "project", Some("p1"), "PLAY").await;
    assert_eq!(needed(&pool, "s-org").await, ["Firebase of Kite"]);
    assert!(needed(&pool, "s-coin").await.is_empty());

    exec(&pool, "DELETE FROM secrets WHERE id = 's-org'").await;
    assert_eq!(
        needed(&pool, "s-coin").await,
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
        project_name: None,
        pipeline_id: None,
        pipeline_name: None,
        value_encrypted: crypto::encrypt(value, &KEY).unwrap(),
        created_at: 0,
        updated_at: 0,
        updated_by: None,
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

#[tokio::test]
async fn an_account_is_removed_from_one_app_or_all_before_it_is_deleted() {
    let pool = pool().await;
    let play = stored(&pool, "s-org").await;
    let removed = manage::detach(&pool, &play, Some("p2")).await.unwrap();
    assert_eq!(
        removed.iter().map(name_use).collect::<Vec<_>>(),
        ["Firebase of Kite"]
    );
    assert_eq!(
        needed(&pool, "s-org").await,
        ["Google Play of Coin", "Firebase of Coin"]
    );

    // The pipeline took the account from the connection. Its upload stays on,
    // so connecting the app again is all it takes.
    manage::detach(&pool, &play, None).await.unwrap();
    assert!(needed(&pool, "s-org").await.is_empty());
    let enabled: i64 = sqlx::query_scalar("SELECT enabled FROM pipeline_publish_targets")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(enabled, 1);
    manage::remove(&pool, &play).await.unwrap();
    assert!(manage::find(&pool, "s-org").await.unwrap().is_none());
}

#[tokio::test]
async fn what_uses_a_secret_follows_its_new_name_and_owner() {
    use manage::Owner::{App, Same, Shared};
    let pool = pool().await;
    exec(
        &pool,
        "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
         VALUES ('pl2', 'p2', 'Beta', 0, 0)",
    )
    .await;
    exec(
        &pool,
        "INSERT INTO pipeline_publish_targets \
           (id, pipeline_id, store, enabled, config, created_at, updated_at) \
         VALUES ('t2', 'pl2', 'google_play', 1, '{\"service_account_secret\":\"PLAY\"}', 0, 0)",
    )
    .await;
    // Coin's own account keeps its name and its users.
    secret(&pool, "s-coin", "project", Some("p1"), "PLAY").await;
    rename(&pool, "s-org", "STORE", Same).await.unwrap();
    assert_eq!(
        needed(&pool, "s-org").await,
        ["the pipeline Beta of Kite", "Firebase of Kite"]
    );
    assert_eq!(
        needed(&pool, "s-coin").await,
        ["Google Play of Coin", "Firebase of Coin"]
    );

    // Taken names, and names an app's own secret would answer to.
    assert_eq!(
        rename(&pool, "s-coin", "STORE", Shared).await,
        Err("secret_exists".into())
    );
    secret(&pool, "s-kite", "project", Some("p2"), "UPLOAD").await;
    assert_eq!(
        rename(&pool, "s-org", "UPLOAD", Same).await,
        Err("name_shadowed".into())
    );

    // Only Kite uses it, so Kite can keep it and Coin cannot.
    assert_eq!(
        rename(&pool, "s-org", "STORE", App("p1".into())).await,
        Err("credential_in_use".into())
    );
    rename(&pool, "s-org", "STORE", App("p2".into()))
        .await
        .unwrap();
    rename(&pool, "s-coin", "PLAY", Shared).await.unwrap();
    assert_eq!(needed(&pool, "s-org").await.len(), 2);
    assert_eq!(needed(&pool, "s-coin").await.len(), 2);
}

#[test]
fn a_file_names_an_apps_own_secret_before_a_shared_one() {
    let place = |id: &str, project: Option<&str>| SecretPlace {
        id: id.into(),
        name: "TOKEN".into(),
        scope: if project.is_some() {
            Scope::Project
        } else {
            Scope::Instance
        },
        project_id: project.map(str::to_string),
        project_name: None,
        pipeline_id: None,
        pipeline_name: None,
        value_encrypted: String::new(),
        created_at: 0,
        updated_at: 0,
        updated_by: None,
    };
    let secrets = [place("shared", None), place("own", Some("p1"))];
    let mut listed: Vec<Credential> = secrets
        .iter()
        .map(|secret| Credential {
            id: secret.id.clone(),
            kind: CredentialKind::Secret,
            scope: secret.scope.into(),
            name: secret.name.clone(),
            project_id: secret.project_id.clone(),
            project_name: None,
            pipeline_id: None,
            pipeline_name: None,
            detail: None,
            issuer_id: None,
            expires_at: None,
            overridden: false,
            used_by: Vec::new(),
            named_in: Vec::new(),
            created_at: 0,
            updated_at: 0,
            updated_by: None,
        })
        .collect();
    let file = |project: &str| {
        (
            CredentialMention {
                project_id: project.into(),
                project_name: project.into(),
                path: ".oore.yaml".into(),
            },
            vec![NamedCredential {
                kind: NamedCredentialKind::Secret,
                name: "TOKEN".into(),
            }],
        )
    };
    note_mentions(&mut listed, &secrets, &[file("p1"), file("p2")]);
    assert_eq!(listed[0].named_in[0].project_id, "p2");
    assert_eq!(listed[1].named_in[0].project_id, "p1");
    assert_eq!(listed[0].named_in.len() + listed[1].named_in.len(), 2);
}

/// Keys pipelines held from before keys were stored apart become keys that
/// people can see, use and delete.
#[tokio::test]
async fn keys_that_pipelines_held_are_listed() {
    let pool = pool().await;
    for sql in [
        "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
         VALUES ('pl2', 'p1', 'Beta', 0, 0), ('pl3', 'p2', 'Kite', 0, 0)",
        "INSERT INTO app_store_connect_keys \
           (id, name, key_id, issuer_id, private_key_encrypted, project_id, created_at, updated_at) \
         VALUES ('k1', 'Kite', 'KITE', 'issuer', 'x', 'p2', 0, 0)",
        // Two of Coin's pipelines hold one key; Kite's is stored already.
        "INSERT INTO pipeline_ios_signing_settings \
           (id, pipeline_id, enabled, mode, api_key_id, api_issuer_id, \
            api_private_key_encrypted, created_at, updated_at) \
         VALUES ('s1', 'pl1', 1, 'api', 'COIN', 'issuer', 'old', 0, 1), \
                ('s2', 'pl2', 0, 'api', 'COIN', 'issuer', 'new', 0, 2), \
                ('s3', 'pl3', 1, 'api', 'KITE', 'issuer', 'y', 0, 0)",
    ] {
        exec(&pool, sql).await;
    }
    let migration = include_str!("../../migrations/131_credential_control.sql");
    let (_, held_keys) = migration.split_once("-- Pipelines still hold").unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("-- {held_keys}")))
        .execute(&pool)
        .await
        .unwrap();

    let keys = crate::app_store_connect_keys::credentials(&pool, Holder::Everyone)
        .await
        .unwrap();
    assert_eq!(keys.len(), 2);
    assert!(keys.iter().all(|key| key.used_by.len() == 1));
    let coin = keys
        .iter()
        .find(|key| key.detail.as_deref() == Some("COIN"))
        .unwrap();
    assert_eq!(coin.project_id.as_deref(), Some("p1"));
    assert_eq!(
        text(
            &pool,
            "SELECT private_key_encrypted FROM app_store_connect_keys WHERE key_id = 'COIN'"
        )
        .await
        .as_deref(),
        Some("new")
    );
    assert_eq!(
        text(
            &pool,
            "SELECT group_concat(api_private_key_encrypted) FROM pipeline_ios_signing_settings"
        )
        .await,
        None
    );
}

/// Files that a pipeline with signing off still holds can be found and
/// deleted.
#[tokio::test]
async fn files_a_pipeline_kept_can_be_deleted() {
    let pool = pool().await;
    exec(
        &pool,
        "INSERT INTO pipeline_android_signing_profiles \
           (id, pipeline_id, build_type, enabled, keystore_filename, keystore_encrypted, \
            created_at, updated_at) \
         VALUES ('a1', 'pl1', 'release', 1, 'old.jks', 'x', 0, 0)",
    )
    .await;
    assert_eq!(needed(&pool, "a1").await, ["the pipeline Release of Coin"]);
    let file = stored(&pool, "a1").await;
    manage::detach(&pool, &file, None).await.unwrap();
    assert!(needed(&pool, "a1").await.is_empty());
    manage::remove(&pool, &file).await.unwrap();
    assert!(
        manage::pipeline_files(&pool, None)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn removing_a_key_stops_what_signed_with_it() {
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

    use crate::app_store_connect_keys::credentials as keys;
    assert_eq!(
        needed(&pool, "k1").await,
        ["the pipeline Release of Coin", "the App Store of Kite"]
    );
    assert_eq!(needed(&pool, "i1").await, ["the pipeline Release of Coin"]);
    // An app is told only of its own uses.
    let of_kite = keys(&pool, Holder::App("p2")).await.unwrap();
    assert_eq!(of_kite[0].used_by.len(), 1);

    let key = stored(&pool, "k1").await;
    assert!(manage::remove(&pool, &key).await.is_err());
    manage::detach(&pool, &key, Some("p2")).await.unwrap();
    assert_eq!(needed(&pool, "k1").await, ["the pipeline Release of Coin"]);
    let identity = stored(&pool, "i1").await;
    for stored in [&key, &identity] {
        manage::detach(&pool, stored, None).await.unwrap();
        manage::remove(&pool, stored).await.unwrap();
    }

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
        names(keys(&pool, Holder::App("p1")).await.unwrap()),
        ["Coin", "Team"]
    );
    assert_eq!(
        names(keys(&pool, Holder::App("p2")).await.unwrap()),
        ["Team"]
    );
    assert_eq!(
        names(keys(&pool, Holder::Organization).await.unwrap()),
        ["Team"]
    );
    assert!(usable_in_project(&pool, "k1", "p1").await.unwrap());
    assert!(!usable_in_project(&pool, "k1", "p2").await.unwrap());
}

/// `users_of_each` answers for all secrets at once; it must agree with
/// `users_of` for every secret, whatever shadows what.
#[test]
fn every_secrets_users_match_asking_one_at_a_time() {
    let mut seed = 0x9e37_79b9_u64;
    let mut pick = |below: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % below
    };
    for round in 0..300 {
        let mut secrets: Vec<SecretPlace> = (0..pick(9))
            .map(|index| {
                let scope = [Scope::Instance, Scope::Project, Scope::Pipeline][pick(3) as usize];
                let project = format!("p{}", pick(3));
                SecretPlace {
                    // Some ids are also another secret's name.
                    id: if pick(6) == 0 {
                        format!("N{}", pick(3))
                    } else {
                        format!("s{index}")
                    },
                    name: format!("N{}", pick(3)),
                    scope,
                    project_id: (scope != Scope::Instance).then(|| project.clone()),
                    project_name: None,
                    pipeline_id: (scope == Scope::Pipeline)
                        .then(|| format!("{project}-pl{}", pick(2))),
                    pipeline_name: None,
                    value_encrypted: String::new(),
                    created_at: 0,
                    updated_at: 0,
                    updated_by: None,
                }
            })
            .collect();
        // Ids are unique in the table.
        secrets.dedup_by(|a, b| a.id == b.id);
        let mut seen = std::collections::HashSet::new();
        secrets.retain(|secret| seen.insert(secret.id.clone()));
        let uses: Vec<AccountUse> = (0..pick(12))
            .map(|_| {
                let project = format!("p{}", pick(3));
                let pipeline = (pick(2) == 0).then(|| format!("{project}-pl{}", pick(2)));
                AccountUse {
                    secret: if pick(4) == 0 {
                        format!("s{}", pick(9))
                    } else {
                        format!("N{}", pick(3))
                    },
                    firebase: pipeline.is_none() && pick(2) == 0,
                    project_name: project.clone(),
                    project_id: project,
                    pipeline_name: pipeline.clone(),
                    follows_app: pipeline.is_some() && pick(2) == 0,
                    pipeline_id: pipeline,
                }
            })
            .collect();
        let together = users_of_each(&secrets, &uses);
        assert_eq!(together.len(), secrets.len());
        for (secret, users) in secrets.iter().zip(together) {
            assert_eq!(
                users,
                users_of(secret, &secrets, &uses, false),
                "round {round}, secret {secret:?}, uses {uses:?}"
            );
        }
    }
}
