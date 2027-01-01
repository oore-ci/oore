//! Database rows that the daemon and the `oore` CLI both read or write.

use anyhow::Context;
use sqlx::{Row, SqlitePool};

use crate::{
    BootstrapTokenRecord, OidcConfigRecord, OidcSecretRecord, OwnerRecord, RemoteAuthMode,
    RuntimeMode, SetupSessionRecord, SetupState, SetupStateFile,
};

/// Loads the setup state, or `None` when the database has no row yet.
pub async fn load_setup_state<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
) -> anyhow::Result<Option<SetupStateFile>> {
    let Some(row) = sqlx::query("SELECT * FROM setup_state WHERE id = 1")
        .fetch_optional(executor)
        .await
        .context("failed to query setup_state")?
    else {
        return Ok(None);
    };
    let schema_version: i64 = row.try_get("schema_version")?;
    let instance_id: String = row.try_get("instance_id")?;
    let state_str: String = row.try_get("setup_state")?;
    let setup_state = state_str
        .parse::<SetupState>()
        .map_err(anyhow::Error::msg)?;

    let bootstrap_token = {
        let hash: Option<String> = row.try_get("bootstrap_token_hash")?;
        hash.map(|hash| {
            let expires_at: i64 = row.try_get("bootstrap_token_expires_at").unwrap_or(0);
            let consumed_at: Option<i64> =
                row.try_get("bootstrap_token_consumed_at").unwrap_or(None);
            BootstrapTokenRecord {
                hash,
                expires_at,
                consumed_at,
            }
        })
    };

    let setup_session = {
        let hash: Option<String> = row.try_get("session_hash")?;
        hash.map(|hash| {
            let expires_at: i64 = row.try_get("session_expires_at").unwrap_or(0);
            SetupSessionRecord { hash, expires_at }
        })
    };

    let oidc_config = {
        let issuer_url: Option<String> = row.try_get("oidc_issuer_url")?;
        issuer_url.map(|issuer_url| OidcConfigRecord {
            issuer_url,
            client_id: row.try_get("oidc_client_id").unwrap_or_default(),
            has_client_secret: row.try_get::<i32, _>("oidc_has_client_secret").unwrap_or(0) != 0,
            authorization_endpoint: row
                .try_get("oidc_authorization_endpoint")
                .unwrap_or_default(),
            token_endpoint: row.try_get("oidc_token_endpoint").unwrap_or_default(),
            userinfo_endpoint: row.try_get("oidc_userinfo_endpoint").unwrap_or(None),
            jwks_uri: row.try_get("oidc_jwks_uri").unwrap_or_default(),
            configured_at: row.try_get("oidc_configured_at").unwrap_or(0),
        })
    };

    let oidc_secret = {
        let encrypted: Option<String> = row.try_get("oidc_encrypted_client_secret")?;
        encrypted.map(|encrypted_client_secret| OidcSecretRecord {
            encrypted_client_secret,
            stored_at: row.try_get("oidc_secret_stored_at").unwrap_or(0),
        })
    };

    let owner = {
        let email: Option<String> = row.try_get("owner_email")?;
        email.map(|email| OwnerRecord {
            email,
            oidc_subject: row.try_get("owner_oidc_subject").unwrap_or(None),
            created_at: row.try_get("owner_created_at").unwrap_or(0),
        })
    };

    let created_at: i64 = row.try_get("created_at")?;
    let updated_at: i64 = row.try_get("updated_at")?;

    Ok(Some(SetupStateFile {
        schema_version: u32::try_from(schema_version).context("schema_version out of u32 range")?,
        instance_id,
        setup_state,
        bootstrap_token,
        setup_session,
        oidc_config,
        oidc_secret,
        owner,
        created_at,
        updated_at,
    }))
}

/// Saves how the instance runs, as setup decides it.
pub async fn save_instance_preferences<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    runtime_mode: RuntimeMode,
    remote_auth_mode: RemoteAuthMode,
    now: i64,
) -> anyhow::Result<()> {
    sqlx::query(
        "INSERT INTO instance_preferences (id, key_storage_mode, runtime_mode, remote_auth_mode, updated_by, created_at, updated_at)
         VALUES (1, 'file', ?1, ?2, NULL, ?3, ?3)
         ON CONFLICT(id) DO UPDATE SET
            key_storage_mode = excluded.key_storage_mode,
            runtime_mode = excluded.runtime_mode,
            remote_auth_mode = excluded.remote_auth_mode,
            updated_at = excluded.updated_at",
    )
    .bind(runtime_mode.to_string())
    .bind(remote_auth_mode.to_string())
    .bind(now)
    .execute(executor)
    .await
    .context("failed to save instance preferences")?;
    Ok(())
}

/// Saves the trusted proxy sign-in, as setup decides it.
pub async fn save_trusted_proxy_settings<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    owner_email: Option<&str>,
    user_email_header: &str,
    trusted_proxy_cidrs: &[String],
    encrypted_shared_secret: Option<&str>,
    now: i64,
) -> anyhow::Result<()> {
    let cidrs_json = serde_json::to_string(trusted_proxy_cidrs)
        .context("failed to serialize trusted proxy CIDRs")?;
    sqlx::query(
        "INSERT INTO trusted_proxy_settings (id, user_email_header, setup_owner_email, trusted_proxy_cidrs_json, encrypted_shared_secret, updated_by, created_at, updated_at)
         VALUES (1, ?1, ?2, ?3, ?4, NULL, ?5, ?5)
         ON CONFLICT(id) DO UPDATE SET
            user_email_header = excluded.user_email_header,
            setup_owner_email = excluded.setup_owner_email,
            trusted_proxy_cidrs_json = excluded.trusted_proxy_cidrs_json,
            encrypted_shared_secret = excluded.encrypted_shared_secret,
            updated_at = excluded.updated_at",
    )
    .bind(user_email_header)
    .bind(owner_email)
    .bind(cidrs_json)
    .bind(encrypted_shared_secret)
    .bind(now)
    .execute(executor)
    .await
    .context("failed to save trusted proxy settings")?;
    Ok(())
}

/// Replaces the setup state row.
pub async fn save_setup_state<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    state: &SetupStateFile,
) -> anyhow::Result<()> {
    sqlx::query(
        r#"
        INSERT OR REPLACE INTO setup_state (
            id, schema_version, instance_id, setup_state,
            bootstrap_token_hash, bootstrap_token_expires_at, bootstrap_token_consumed_at,
            session_hash, session_expires_at,
            oidc_issuer_url, oidc_client_id, oidc_has_client_secret,
            oidc_authorization_endpoint, oidc_token_endpoint,
            oidc_userinfo_endpoint, oidc_jwks_uri, oidc_configured_at,
            oidc_encrypted_client_secret, oidc_secret_stored_at,
            owner_email, owner_oidc_subject, owner_created_at,
            created_at, updated_at
        ) VALUES (
            1, ?1, ?2, ?3,
            ?4, ?5, ?6,
            ?7, ?8,
            ?9, ?10, ?11,
            ?12, ?13,
            ?14, ?15, ?16,
            ?17, ?18,
            ?19, ?20, ?21,
            ?22, ?23
        )
        "#,
    )
    .bind(state.schema_version as i64)
    .bind(&state.instance_id)
    .bind(state.setup_state.to_string())
    .bind(state.bootstrap_token.as_ref().map(|t| &t.hash))
    .bind(state.bootstrap_token.as_ref().map(|t| t.expires_at))
    .bind(state.bootstrap_token.as_ref().and_then(|t| t.consumed_at))
    .bind(state.setup_session.as_ref().map(|s| &s.hash))
    .bind(state.setup_session.as_ref().map(|s| s.expires_at))
    .bind(state.oidc_config.as_ref().map(|c| &c.issuer_url))
    .bind(state.oidc_config.as_ref().map(|c| &c.client_id))
    .bind(
        state
            .oidc_config
            .as_ref()
            .map(|c| c.has_client_secret as i32),
    )
    .bind(
        state
            .oidc_config
            .as_ref()
            .map(|c| &c.authorization_endpoint),
    )
    .bind(state.oidc_config.as_ref().map(|c| &c.token_endpoint))
    .bind(
        state
            .oidc_config
            .as_ref()
            .and_then(|c| c.userinfo_endpoint.as_ref()),
    )
    .bind(state.oidc_config.as_ref().map(|c| &c.jwks_uri))
    .bind(state.oidc_config.as_ref().map(|c| c.configured_at))
    .bind(
        state
            .oidc_secret
            .as_ref()
            .map(|s| &s.encrypted_client_secret),
    )
    .bind(state.oidc_secret.as_ref().map(|s| s.stored_at))
    .bind(state.owner.as_ref().map(|o| &o.email))
    .bind(state.owner.as_ref().and_then(|o| o.oidc_subject.as_ref()))
    .bind(state.owner.as_ref().map(|o| o.created_at))
    .bind(state.created_at)
    .bind(state.updated_at)
    .execute(executor)
    .await
    .context("failed to save setup state")?;

    Ok(())
}

/// The stored value that proves which key encrypts this database.
pub async fn load_key_check(pool: &SqlitePool) -> anyhow::Result<Option<String>> {
    sqlx::query_scalar("SELECT check_ciphertext FROM encryption_key_check WHERE id = 1")
        .fetch_optional(pool)
        .await
        .context("failed to load the encryption key check value")
}

/// Whether any column marked as encrypted holds a value.
pub async fn database_holds_ciphertext(pool: &SqlitePool) -> anyhow::Result<bool> {
    for (table, column) in encrypted_columns(pool).await? {
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM {} WHERE {} IS NOT NULL AND {} != '')",
            quote_ident(&table),
            quote_ident(&column),
            quote_ident(&column),
        );
        let exists: bool = // Identifiers come from sqlite_master and are quoted.
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .fetch_one(pool)
            .await
            .with_context(|| format!("failed to inspect {table}.{column}"))?;
        if exists {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every `(table, column)` whose column name marks it as holding ciphertext.
pub async fn encrypted_columns(pool: &SqlitePool) -> anyhow::Result<Vec<(String, String)>> {
    let rows = sqlx::query(
        "SELECT m.name AS table_name, c.name AS column_name
         FROM sqlite_master m, pragma_table_info(m.name) c
         WHERE m.type = 'table'
           AND m.name NOT LIKE 'sqlite_%'
           AND m.name NOT LIKE '_sqlx_%'
           AND c.name LIKE '%encrypted%'
         ORDER BY m.name, c.cid",
    )
    .fetch_all(pool)
    .await
    .context("failed to list encrypted columns")?;
    rows.iter()
        .map(|row| Ok((row.try_get("table_name")?, row.try_get("column_name")?)))
        .collect()
}

pub fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
