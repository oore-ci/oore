//! What a build of a pipeline with its own certificate and profiles gets to
//! sign with, and when it gets nothing.

use super::tests::{expired_p12, test_p12};
use super::*;

const KEY: [u8; 32] = [7; 32];
/// The end of the year 9999.
const FAR_AWAY: i64 = 253_402_300_799;
const LONG_AGO: i64 = 1;

const PIPELINE: &[&str] = &[
    "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
     VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
    "INSERT INTO projects (id, name, created_by, created_at, updated_at) VALUES ('p1', 'Kite', 'u1', 0, 0)",
    "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) VALUES ('pl1', 'p1', 'iOS', 0, 0)",
    "INSERT INTO builds (id, project_id, pipeline_id, build_number, status, trigger_type, queued_at, created_at, updated_at) \
     VALUES ('b1', 'p1', 'pl1', 1, 'running', 'manual', 0, 0, 0)",
];

fn seal(value: &str) -> String {
    crypto::encrypt(value, &KEY).unwrap()
}

/// The pipeline `pl1`, which signs `com.example.kite` and its widget with an
/// uploaded certificate and a profile for each.
async fn signed_pipeline() -> SqlitePool {
    let pool = crate::store::test_db::pool_with_sql(PIPELINE).await;
    let (p12, password) = test_p12("ABCDEF");
    sqlx::query(
        "INSERT INTO pipeline_ios_signing_settings (id, pipeline_id, enabled, mode, team_id, export_method, \
           bundle_ids_json, p12_filename, p12_encrypted, p12_password_encrypted, created_at, updated_at) \
         VALUES ('s1', 'pl1', 1, 'manual', 'TEAM123456', 'app_store', \
           '[\"com.example.kite\",\"com.example.kite.widget\"]', 'dist.p12', ?1, ?2, 0, 0)",
    )
    .bind(seal(&encode_b64(&p12)))
    .bind(seal(&password))
    .execute(&pool)
    .await
    .unwrap();
    for bundle_id in ["com.example.kite", "com.example.kite.widget"] {
        sqlx::query(
            "INSERT INTO pipeline_ios_provisioning_profiles (id, pipeline_id, bundle_id, profile_filename, \
               profile_encrypted, expires_at, created_at, updated_at) \
             VALUES (?1, 'pl1', ?1, ?1 || '.mobileprovision', ?2, ?3, 0, 0)",
        )
        .bind(bundle_id)
        .bind(seal("cHJvZmlsZQ=="))
        .bind(FAR_AWAY)
        .execute(&pool)
        .await
        .unwrap();
    }
    pool
}

/// The bundle IDs whose profiles build `b1` gets, or why it may not sign.
async fn profiles(pool: &SqlitePool) -> Result<Vec<String>, String> {
    match job_ios_signing(pool, &KEY, "pl1", "b1").await {
        Ok(response) => Ok(response
            .bundle
            .expect("a signing bundle")
            .provisioning_profiles
            .into_iter()
            .map(|profile| profile.bundle_id)
            .collect()),
        Err((_, body)) => Err(body.0.error),
    }
}

async fn expire(pool: &SqlitePool, bundle_id: &str) {
    sqlx::query("UPDATE pipeline_ios_provisioning_profiles SET expires_at = ?1 WHERE id = ?2")
        .bind(LONG_AGO)
        .bind(bundle_id)
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn a_build_never_signs_with_an_expired_profile() {
    let pool = signed_pipeline().await;
    let both = ["com.example.kite", "com.example.kite.widget"];
    assert_eq!(profiles(&pool).await.unwrap(), both);

    expire(&pool, "com.example.kite.widget").await;
    assert_eq!(profiles(&pool).await.unwrap(), ["com.example.kite"]);

    expire(&pool, "com.example.kite").await;
    let error = profiles(&pool).await.unwrap_err();
    assert!(error.contains("no provisioning profiles"), "{error}");
    for expired in both {
        assert!(
            error.contains(&format!("{expired} expired on 1970-01-01")),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_build_gets_no_profile_of_an_app_the_pipeline_no_longer_signs() {
    let pool = signed_pipeline().await;
    sqlx::query(
        "UPDATE pipeline_ios_signing_settings SET bundle_ids_json = '[\"com.example.kite\"]'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(profiles(&pool).await.unwrap(), ["com.example.kite"]);
}

#[tokio::test]
async fn a_password_that_does_not_open_the_certificate_fails_before_the_mac_does() {
    let pool = signed_pipeline().await;
    sqlx::query("UPDATE pipeline_ios_signing_settings SET p12_password_encrypted = ?1")
        .bind(seal("not-the-password"))
        .execute(&pool)
        .await
        .unwrap();
    let error = profiles(&pool).await.unwrap_err();
    assert!(error.contains("password does not match"), "{error}");
    assert!(!error.contains("not-the-password"), "{error}");
}

/// Without this the build would go on and end in an unsigned app.
#[tokio::test]
async fn signing_that_lacks_a_part_fails_the_build_and_names_the_part() {
    for (missing, named) in [
        (
            "pipeline_ios_signing_settings SET team_id = NULL",
            "team_id",
        ),
        (
            "pipeline_ios_signing_settings SET p12_encrypted = NULL",
            "p12 payload",
        ),
        (
            "pipeline_ios_signing_settings SET p12_password_encrypted = NULL",
            "p12 password",
        ),
        (
            "pipeline_ios_provisioning_profiles SET profile_encrypted = NULL WHERE id = 'com.example.kite.widget'",
            "com.example.kite.widget",
        ),
    ] {
        let pool = signed_pipeline().await;
        sqlx::query(sqlx::AssertSqlSafe(format!("UPDATE {missing}")))
            .execute(&pool)
            .await
            .unwrap();
        let error = profiles(&pool).await.unwrap_err();
        assert!(error.contains(named), "{missing}: {error}");
    }
}

#[tokio::test]
async fn an_expired_uploaded_certificate_fails_the_build_and_is_named() {
    let pool = signed_pipeline().await;
    let (p12, password) = expired_p12("ABCDEF");
    sqlx::query(
        "UPDATE pipeline_ios_signing_settings SET p12_encrypted = ?1, p12_password_encrypted = ?2",
    )
    .bind(seal(&encode_b64(&p12)))
    .bind(seal(&password))
    .execute(&pool)
    .await
    .unwrap();
    let error = profiles(&pool).await.unwrap_err();
    assert!(
        error.contains("certificate dist.p12 expired on 2000-01-02"),
        "{error}"
    );
}

/// A signed provisioning profile for `bundle_id`, like one from Apple.
fn profile(bundle_id: &str, end: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str| dir.path().join(name).to_string_lossy().into_owned();
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
         <key>UUID</key><string>{bundle_id}</string>\
         <key>TeamIdentifier</key><array><string>TEAM123456</string></array>\
         <key>ExpirationDate</key><date>{end}</date>\
         <key>Entitlements</key><dict><key>application-identifier</key>\
         <string>TEAM123456.{bundle_id}</string></dict></dict></plist>"
    );
    fs::write(file("profile.plist"), plist).unwrap();
    let openssl = |args: &str| {
        let output = Command::new("openssl")
            .current_dir(dir.path())
            .args(args.split(' '))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    openssl("req -x509 -newkey rsa:2048 -nodes -subj /CN=Apple -keyout key.pem -out cert.pem");
    openssl(
        "smime -sign -binary -nodetach -outform DER -signer cert.pem -inkey key.pem \
         -in profile.plist -out signed",
    );
    fs::read(file("signed")).unwrap()
}

/// Puts an identity in the app's library whose summary claims it ends at
/// `summary_end`, whatever its files say.
async fn library_identity(
    pool: &SqlitePool,
    (p12, password): (Vec<u8>, String),
    profiles: &[(&str, &str)],
    summary_end: i64,
) {
    let profiles: Vec<_> = profiles
        .iter()
        .map(|(bundle_id, end)| RunnerIosProvisioningProfile {
            bundle_id: bundle_id.to_string(),
            profile_filename: format!("{bundle_id}.mobileprovision"),
            profile_base64: encode_b64(&profile(bundle_id, end)),
            profile_uuid: None,
            profile_name: None,
        })
        .collect();
    let material = crate::signing_identities::Material::IosDistribution {
        team_id: "TEAM123456".into(),
        export_method: IosExportMethod::AppStore,
        p12_filename: "library.p12".into(),
        p12_base64: encode_b64(&p12),
        p12_password: password,
        profiles,
    };
    sqlx::query(
        "INSERT INTO project_signing_identities \
           (id, project_id, name, kind, material_encrypted, summary, created_at, updated_at) \
         VALUES ('i1', 'p1', 'Store', 'ios_distribution', ?1, ?2, 0, 0)",
    )
    .bind(seal(&serde_json::to_string(&material).unwrap()))
    .bind(serde_json::json!({ "expires_at": summary_end, "profiles": [] }).to_string())
    .execute(pool)
    .await
    .unwrap();
}

const VALID: &str = "2999-01-01T00:00:00Z";
const EXPIRED: &str = "2001-02-03T04:05:06Z";

/// The two ways a build gets an identity: its pipeline picks it, or its
/// workflow names it.
const PICKS: [&str; 2] = [
    "UPDATE pipeline_ios_signing_settings SET identity_id = 'i1'",
    r#"UPDATE builds SET config_snapshot = '{"signing_identities":{"ios":"i1"}}'"#,
];

#[tokio::test]
async fn an_expired_certificate_of_the_library_fails_the_build_and_is_named() {
    for pick in PICKS {
        let pool = signed_pipeline().await;
        library_identity(
            &pool,
            expired_p12("ABCDEF"),
            &[("com.example.kite", VALID)],
            FAR_AWAY,
        )
        .await;
        sqlx::query(pick).execute(&pool).await.unwrap();
        let error = profiles(&pool).await.unwrap_err();
        assert!(
            error.contains("certificate library.p12 expired on 2000-01-02"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn an_expired_profile_of_the_library_never_reaches_a_build() {
    for pick in PICKS {
        let pool = signed_pipeline().await;
        library_identity(
            &pool,
            test_p12("ABCDEF"),
            &[("com.example.kite", VALID), ("com.example.old", EXPIRED)],
            FAR_AWAY,
        )
        .await;
        sqlx::query(pick).execute(&pool).await.unwrap();
        assert_eq!(profiles(&pool).await.unwrap(), ["com.example.kite"]);

        let pool = signed_pipeline().await;
        library_identity(
            &pool,
            test_p12("ABCDEF"),
            &[("com.example.old", EXPIRED)],
            FAR_AWAY,
        )
        .await;
        sqlx::query(pick).execute(&pool).await.unwrap();
        let error = profiles(&pool).await.unwrap_err();
        assert!(
            error.contains("com.example.old expired on 2001-02-03"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_wrong_stored_date_does_not_stop_a_build_whose_files_are_valid() {
    for pick in PICKS {
        let pool = signed_pipeline().await;
        library_identity(
            &pool,
            test_p12("ABCDEF"),
            &[("com.example.kite", VALID)],
            LONG_AGO,
        )
        .await;
        sqlx::query(pick).execute(&pool).await.unwrap();
        assert_eq!(profiles(&pool).await.unwrap(), ["com.example.kite"]);
    }
}

#[tokio::test]
async fn a_pipelines_own_profile_counts_by_the_date_in_the_file() {
    let pool = signed_pipeline().await;
    for (bundle_id, end, stored) in [
        ("com.example.kite", VALID, Some(LONG_AGO)),
        ("com.example.kite.widget", EXPIRED, None),
    ] {
        sqlx::query(
            "UPDATE pipeline_ios_provisioning_profiles SET profile_encrypted = ?1, expires_at = ?2 WHERE id = ?3",
        )
        .bind(seal(&encode_b64(&profile(bundle_id, end))))
        .bind(stored)
        .bind(bundle_id)
        .execute(&pool)
        .await
        .unwrap();
    }
    assert_eq!(profiles(&pool).await.unwrap(), ["com.example.kite"]);
}

/// A Keychain export after a renewal holds both certificates.
#[tokio::test]
async fn an_old_certificate_next_to_its_renewal_does_not_stop_a_build() {
    let dir = tempfile::tempdir().unwrap();
    let openssl = |args: &str| {
        let output = Command::new("openssl")
            .current_dir(dir.path())
            .args(args.split(' '))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    let (old, password) = expired_p12("ABCDEF");
    fs::write(dir.path().join("old.p12"), old).unwrap();
    openssl(&format!(
        "pkcs12 -in old.p12 -nocerts -nodes -passin pass:{password} -out key.pem"
    ));
    openssl(&format!(
        "pkcs12 -in old.p12 -nokeys -passin pass:{password} -out old.pem"
    ));
    let certificate = |name: &str, file: &str| {
        openssl(&format!(
            "req -new -x509 -days 30 -subj /CN={name} -key key.pem -out {file}"
        ));
    };
    certificate("Apple_Distribution", "new.pem");
    certificate("Apple_Authority", "authority.pem");
    let read = |name: &str| fs::read_to_string(dir.path().join(name)).unwrap();
    for (first, second, signs) in [
        ("old.pem", "new.pem", true),
        ("new.pem", "old.pem", true),
        ("old.pem", "authority.pem", false),
    ] {
        fs::write(
            dir.path().join("both.pem"),
            format!("{}\n{}", read(first), read(second)),
        )
        .unwrap();
        openssl("pkcs12 -export -inkey key.pem -in both.pem -out both.p12 -passout pass:both");
        let p12 = fs::read(dir.path().join("both.p12")).unwrap();
        let pool = signed_pipeline().await;
        library_identity(
            &pool,
            (p12, "both".into()),
            &[("com.example.kite", VALID)],
            LONG_AGO,
        )
        .await;
        sqlx::query(PICKS[0]).execute(&pool).await.unwrap();
        assert_eq!(profiles(&pool).await.is_ok(), signs, "{first} {second}");
    }
}
