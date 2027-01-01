use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::{env, fs};

use anyhow::Context;
use oore_contract::storage::{load_setup_state, save_setup_state};
use oore_contract::{SetupState, SetupStateFile};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::{Connection, SqlitePool};
use uuid::Uuid;

use crate::util::{now_unix, resolve_oored_data_dir};

/// Embedded SQLite migrations, compiled once for the entire crate.
pub(crate) static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// SQLite-backed state store for the setup state machine.
pub struct SetupStore {
    pool: SqlitePool,
    path: PathBuf,
}

/// Migration 91 commits by itself, before sqlx records it. A daemon stopped in
/// between would run it again on every start and fail, so record it here.
/// Migration 68 does the same, but can run twice.
async fn record_interrupted_migration(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    let done: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('app_store_release_links') \
                        WHERE name = 'notified_error') \
            AND EXISTS (SELECT 1 FROM pragma_table_info('_sqlx_migrations'))",
    )
    .fetch_one(pool)
    .await?;
    if let Some(migration) = MIGRATOR.iter().find(|m| done && m.version == 91) {
        sqlx::query(
            "INSERT OR IGNORE INTO _sqlx_migrations \
             (version, description, success, checksum, execution_time) \
             VALUES (?1, ?2, TRUE, ?3, -1)",
        )
        .bind(migration.version)
        .bind(&*migration.description)
        .bind(&*migration.checksum)
        .execute(pool)
        .await?;
    }
    Ok(())
}

impl SetupStore {
    /// Create a new store by connecting to the SQLite database at `path`.
    pub async fn connect(path: PathBuf) -> anyhow::Result<Self> {
        let path = if path.is_absolute() {
            path
        } else {
            env::current_dir()
                .context("failed to resolve the current directory")?
                .join(path)
        };

        if let Some(parent) = path.parent() {
            let parent_existed = parent.try_exists().with_context(|| {
                format!("failed to inspect data directory {}", parent.display())
            })?;
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory: {}", parent.display()))?;
            let default_database = resolve_oored_data_dir()?.join("oore.db");
            if !parent_existed || path == default_database {
                secure_data_directory(parent)?;
            } else {
                validate_existing_data_directory(parent)?;
            }
        }
        secure_database_file(&path)?;

        #[cfg(test)]
        if fs::metadata(&path).map(|m| m.len() == 0).unwrap_or(false) {
            fs::write(&path, test_db::template_db_bytes().await)
                .with_context(|| format!("failed to seed test database {}", path.display()))?;
        }

        let options = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .busy_timeout(std::time::Duration::from_secs(5));
        #[cfg(test)]
        let options = options.synchronous(sqlx::sqlite::SqliteSynchronous::Off);

        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            // SQLite ends a transaction itself on an error such as a full disk.
            // sqlx then fails to roll it back and counts it as open, so the
            // connection's next failed transaction would keep the write lock
            // until a restart. Such a connection is closed instead.
            .after_release(|conn, _| {
                Box::pin(async move {
                    // Lets a rollback that is still on its way finish.
                    conn.ping().await?;
                    Ok(!conn.is_in_transaction())
                })
            })
            .connect_with(options)
            .await
            .with_context(|| format!("failed to connect to SQLite database: {}", path.display()))?;

        record_interrupted_migration(&pool)
            .await
            .context("failed to check for an interrupted database migration")?;
        MIGRATOR
            .run(&pool)
            .await
            .context("failed to run database migrations")?;

        // Do not reopen the database path while this pool is live. On POSIX,
        // closing another descriptor for the same file can release the
        // process-wide advisory locks that SQLite uses for its WAL.

        Ok(Self { pool, path })
    }

    /// Resolve the database path from (in priority order):
    /// 1. Explicit `override_path` argument
    /// 3. Default: `<data_root>/oore.db` where data root is:
    ///    `OORED_DATA_DIR` -> `OORE_DATA_DIR` -> `dirs::data_dir()/oore`
    pub fn resolve_path(override_path: Option<&str>) -> anyhow::Result<PathBuf> {
        if let Some(p) = override_path {
            return Ok(PathBuf::from(p));
        }

        Ok(resolve_oored_data_dir()?.join("oore.db"))
    }

    /// Load the setup state from the database.
    pub async fn load(&self) -> anyhow::Result<SetupStateFile> {
        load_setup_state(&self.pool)
            .await?
            .context("no setup state row found — call init_if_missing first")
    }

    /// Save the setup state to the database (INSERT OR REPLACE, transactional).
    pub async fn save(&self, state: &SetupStateFile) -> anyhow::Result<()> {
        save_setup_state(&self.pool, state).await
    }

    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    /// Return the absolute path backing this store.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// If no setup state row exists, create one with initial
    /// `BootstrapPending` state, a fresh UUID instance id, and the current
    /// timestamp. If it already exists, just load and return it.
    pub async fn init_if_missing(&self) -> anyhow::Result<SetupStateFile> {
        let existing = sqlx::query("SELECT id FROM setup_state WHERE id = 1")
            .fetch_optional(&self.pool)
            .await
            .context("failed to check for existing setup state")?;

        if existing.is_some() {
            return self.load().await;
        }

        let now = now_unix();
        let state = SetupStateFile {
            schema_version: SetupStateFile::CURRENT_SCHEMA_VERSION,
            instance_id: Uuid::new_v4().to_string(),
            setup_state: SetupState::BootstrapPending,
            bootstrap_token: None,
            setup_session: None,
            oidc_config: None,
            oidc_secret: None,
            owner: None,
            created_at: now,
            updated_at: now,
        };

        self.save(&state).await?;

        Ok(state)
    }
}

fn current_effective_uid() -> u32 {
    // SAFETY: `geteuid` has no pointer arguments or failure state.
    unsafe { libc::geteuid() }
}

fn secure_data_directory(path: &Path) -> anyhow::Result<()> {
    validate_data_directory_owner(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to secure data directory {}", path.display()))
}

fn validate_existing_data_directory(path: &Path) -> anyhow::Result<()> {
    let metadata = validate_data_directory_owner(path)?;
    anyhow::ensure!(
        metadata.permissions().mode() & 0o022 == 0,
        "existing custom database directory is writable by another account: {}",
        path.display()
    );
    Ok(())
}

fn validate_data_directory_owner(path: &Path) -> anyhow::Result<fs::Metadata> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("failed to inspect data directory {}", path.display()))?;
    anyhow::ensure!(
        metadata.file_type().is_dir()
            && !metadata.file_type().is_symlink()
            && metadata.uid() == current_effective_uid(),
        "data directory has an unexpected owner or type: {}",
        path.display()
    );
    Ok(metadata)
}

fn secure_database_file(path: &Path) -> anyhow::Result<()> {
    let file = match fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("failed to open database {}", path.display()))?,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to create database {}", path.display()));
        }
    };
    let metadata = file
        .metadata()
        .with_context(|| format!("failed to inspect database {}", path.display()))?;
    anyhow::ensure!(
        metadata.file_type().is_file() && metadata.uid() == current_effective_uid(),
        "database has an unexpected owner or type: {}",
        path.display()
    );
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to secure database {}", path.display()))
}

/// Write an entry to the audit_logs table.
pub async fn write_audit_log(
    pool: &SqlitePool,
    actor_id: Option<&str>,
    action: &str,
    resource_type: &str,
    resource_id: Option<&str>,
    details: Option<&str>,
) -> anyhow::Result<()> {
    let now = now_unix();
    // The API token the request signed in with, when it used one.
    let grant = crate::session::current_grant();
    sqlx::query(
        "INSERT INTO audit_logs (actor_id, action, resource_type, resource_id, details, created_at, token_id, token_name) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )
    .bind(actor_id)
    .bind(action)
    .bind(resource_type)
    .bind(resource_id)
    .bind(details)
    .bind(now)
    .bind(grant.as_ref().map(|g| g.id.clone()))
    .bind(grant.as_ref().map(|g| g.name.clone()))
    .execute(pool)
    .await
    .context("failed to write audit log")?;
    Ok(())
}

/// Makes `email` the active owner with this sign-in subject, and returns the
/// user's id. An account whose email differs only by letter case is the same
/// person: with several, the one spelled this way, then the one made first.
pub(crate) async fn upsert_owner(
    pool: &SqlitePool,
    email: &str,
    oidc_subject: &str,
    now: i64,
) -> sqlx::Result<String> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await?;
    let known: Option<String> = sqlx::query_scalar(
        "SELECT id FROM users WHERE lower(email) = lower(?1) \
         ORDER BY (email = ?1) DESC, rowid LIMIT 1",
    )
    .bind(email)
    .fetch_optional(&mut *transaction)
    .await?;
    let id = match known {
        Some(id) => {
            sqlx::query(
                "UPDATE users SET oidc_subject = ?2, display_name = ?3, role = 'owner', \
                    status = 'active', updated_at = ?4 WHERE id = ?1",
            )
            .bind(&id)
            .bind(oidc_subject)
            .bind(email)
            .bind(now)
            .execute(&mut *transaction)
            .await?;
            id
        }
        None => {
            let id = Uuid::new_v4().to_string();
            sqlx::query(
                "INSERT INTO users (id, email, oidc_subject, display_name, role, status, created_at, updated_at) \
                 VALUES (?1, ?2, ?3, ?2, 'owner', 'active', ?4, ?4)",
            )
            .bind(&id)
            .bind(email)
            .bind(oidc_subject)
            .bind(now)
            .execute(&mut *transaction)
            .await?;
            id
        }
    };
    transaction.commit().await?;
    Ok(id)
}

/// Fire-and-forget wrapper around [`write_audit_log`] that logs a warning on failure.
pub async fn audit_event(
    pool: &SqlitePool,
    actor_id: Option<&str>,
    action: &str,
    resource_type: &str,
    resource_id: Option<&str>,
    details: Option<&str>,
) {
    if let Err(e) =
        write_audit_log(pool, actor_id, action, resource_type, resource_id, details).await
    {
        tracing::warn!(error = %e, action, resource_type, "failed to write audit log");
    }
}

#[cfg(test)]
mod connection_tests {
    use super::test_db::TestDaemon;

    #[tokio::test]
    async fn a_transaction_sqlite_ended_does_not_block_later_writes() {
        let daemon = TestDaemon::start(&["CREATE TABLE notes (id INTEGER PRIMARY KEY)"]).await;
        // More than the pool has connections, so each is used again.
        for id in 0..12 {
            // What SQLite does by itself when the disk is full.
            let mut ended = daemon.pool.begin().await.unwrap();
            sqlx::raw_sql("ROLLBACK")
                .execute(&mut *ended)
                .await
                .unwrap();
            drop(ended);
            // Another change that fails.
            let mut failed = daemon.pool.begin().await.unwrap();
            sqlx::query("INSERT INTO notes VALUES (?1)")
                .bind(id)
                .execute(&mut *failed)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO notes VALUES (100)")
            .execute(&daemon.pool)
            .await
            .unwrap();
        let kept: Vec<i64> = sqlx::query_scalar("SELECT id FROM notes")
            .fetch_all(&daemon.pool)
            .await
            .unwrap();
        assert_eq!(kept, [100]);
    }
}

#[cfg(test)]
pub(crate) mod test_db {
    use sqlx::SqlitePool;
    use sqlx::sqlite::{SqliteOwnedBuf, SqlitePoolOptions};
    use tokio::sync::OnceCell;

    use super::MIGRATOR;

    /// Owner `u1`, their app `p1` and its pipeline `pl1`.
    pub(crate) const APP: &str = "\
        INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
            VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0); \
        INSERT INTO projects (id, name, created_by, created_at, updated_at) \
            VALUES ('p1', 'App', 'u1', 0, 0); \
        INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
            VALUES ('pl1', 'p1', 'main', 0, 0)";

    static TEMPLATE_DB_BYTES: OnceCell<Vec<u8>> = OnceCell::const_new();

    async fn empty_pool() -> SqlitePool {
        SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("connect test in-memory sqlite")
    }

    /// Serves `app` on a free local port, which it returns.
    pub(crate) async fn serve(app: axum::Router) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        port
    }

    /// Returns a fresh, isolated in-memory SQLite pool with all migrations applied.
    pub(crate) async fn pool() -> SqlitePool {
        let template = SqliteOwnedBuf::try_from(template_db_bytes().await)
            .expect("copy the template database");
        let pool = empty_pool().await;
        pool.acquire()
            .await
            .expect("acquire test connection")
            .deserialize(None, template, false)
            .await
            .expect("load the template database");
        pool
    }

    /// SQL that must work, for setting up a test and looking at what it left.
    pub(crate) trait TestSql {
        /// Runs one or more statements.
        async fn exec(&self, sql: &str);
        async fn exec_all(&self, statements: &[&str]);
        /// The one value `sql` finds.
        async fn scalar<T>(&self, sql: &str) -> T
        where
            T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + Unpin;
    }

    impl TestSql for SqlitePool {
        async fn exec(&self, sql: &str) {
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
                .execute(self)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error}"));
        }

        async fn exec_all(&self, statements: &[&str]) {
            for statement in statements {
                self.exec(statement).await;
            }
        }

        async fn scalar<T>(&self, sql: &str) -> T
        where
            T: for<'r> sqlx::Decode<'r, sqlx::Sqlite> + sqlx::Type<sqlx::Sqlite> + Send + Unpin,
        {
            sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_string()))
                .fetch_one(self)
                .await
                .unwrap_or_else(|error| panic!("{sql}: {error}"))
        }
    }

    /// Returns an isolated in-memory SQLite pool with migrations applied and `statements` executed.
    pub(crate) async fn pool_with_sql(statements: &[&str]) -> SqlitePool {
        let pool = pool().await;
        pool.exec_all(statements).await;
        pool
    }

    /// Returns the bytes of a migrated SQLite database. The migrations run once
    /// per test binary; every test starts from a copy of the result.
    pub(crate) async fn template_db_bytes() -> &'static [u8] {
        TEMPLATE_DB_BYTES
            .get_or_init(|| async {
                let pool = empty_pool().await;
                MIGRATOR.run(&pool).await.expect("run migrations");
                let mut connection = pool.acquire().await.expect("acquire connection");
                let bytes = connection.serialize(None).await.expect("serialize");
                bytes.to_vec()
            })
            .await
    }

    /// Starts a live test router backed by `store` on an ephemeral loopback port
    /// and returns its base URL (`http://127.0.0.1:<port>`).
    pub(crate) async fn spawn_router(store: super::SetupStore, key: Vec<u8>) -> String {
        let metrics = metrics_exporter_prometheus::PrometheusBuilder::new()
            .build_recorder()
            .handle();
        let router = crate::build_router_with_recovery(store, key, metrics, Default::default())
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        base
    }

    /// Reusable live-router test harness backed by a temporary SQLite store.
    pub(crate) struct TestDaemon {
        pub(crate) base: String,
        pub(crate) pool: SqlitePool,
        pub(crate) client: reqwest::Client,
        pub(crate) _dir: tempfile::TempDir,
    }

    impl TestDaemon {
        /// Starts a daemon with `seed_sql` executed before the router starts.
        pub(crate) async fn start(seed_sql: &[&'static str]) -> Self {
            Self::start_with_setup(seed_sql, None).await
        }

        /// Starts a daemon after initializing setup state (optionally overriding it) and running `seed_sql`.
        pub(crate) async fn start_with_setup(
            seed_sql: &[&'static str],
            setup_state: Option<Option<oore_contract::SetupState>>,
        ) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let store = super::SetupStore::connect(dir.path().join("data/oore.db"))
                .await
                .unwrap();
            if let Some(override_state) = setup_state {
                let mut setup = store.init_if_missing().await.unwrap();
                if let Some(state) = override_state {
                    setup.setup_state = state;
                    store.save(&setup).await.unwrap();
                }
            }
            let pool = store.pool().clone();
            pool.exec_all(seed_sql).await;
            let base = spawn_router(store, vec![7u8; 32]).await;
            Self {
                base,
                pool,
                client: reqwest::Client::new(),
                _dir: dir,
            }
        }

        pub(crate) async fn session(&self, user_id: &str) -> String {
            crate::session::SessionStore::new(self.pool.clone())
                .create_session(user_id, 3600)
                .await
                .unwrap()
                .0
        }

        pub(crate) async fn request(
            &self,
            method: &str,
            token: Option<&str>,
            path: &str,
            body: Option<serde_json::Value>,
        ) -> (u16, serde_json::Value) {
            let url = format!("{}{path}", self.base);
            let mut req = match method {
                "GET" => self.client.get(url),
                "POST" => self.client.post(url),
                "PUT" => self.client.put(url),
                "PATCH" => self.client.patch(url),
                "DELETE" => self.client.delete(url),
                other => panic!("unsupported method {other}"),
            };
            if let Some(token) = token {
                req = req.bearer_auth(token);
            }
            if let Some(body) = body {
                req = req.json(&body);
            }
            let response = req.send().await.unwrap();
            let status = response.status().as_u16();
            (
                status,
                response.json().await.unwrap_or(serde_json::Value::Null),
            )
        }

        pub(crate) async fn get(&self, token: &str, path: &str) -> (u16, serde_json::Value) {
            self.request("GET", Some(token), path, None).await
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlx::Row;

    use super::*;

    #[tokio::test]
    async fn starts_after_a_stop_between_a_migration_and_its_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data/oore.db");
        let store = SetupStore::connect(path.clone()).await.unwrap();
        // As it was then: 91 is in, and nothing says so.
        let recorded = "SELECT version, success, checksum FROM _sqlx_migrations ORDER BY version";
        let before: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(recorded)
            .fetch_all(store.pool())
            .await
            .unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 91")
            .execute(store.pool())
            .await
            .unwrap();
        store.pool().close().await;

        let store = SetupStore::connect(path).await.unwrap();

        let after: Vec<(i64, bool, Vec<u8>)> = sqlx::query_as(recorded)
            .fetch_all(store.pool())
            .await
            .unwrap();
        assert_eq!(after, before);
        store.pool().close().await;
    }

    /// Deleting an app deletes its builds and their files one by one. A row
    /// that points at them without an index is a full read for each.
    #[tokio::test]
    async fn deleting_builds_and_artifacts_reads_no_whole_table() {
        let pool = test_db::pool().await;
        let references: Vec<(String, String)> = sqlx::query_as(
            "SELECT m.name, f.\"from\" FROM sqlite_schema m, pragma_foreign_key_list(m.name) f \
             WHERE m.type = 'table' AND (f.\"table\" IN ('builds', 'artifacts') \
                OR f.\"from\" = 'promoted_from_release_id')",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert!(references.len() > 15, "{references:?}");
        for (table, column) in references {
            let plan: String = sqlx::query(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN SELECT 1 FROM {table} WHERE {column} = ?1"
            )))
            .fetch_one(&pool)
            .await
            .unwrap()
            .get("detail");
            assert!(plan.starts_with("SEARCH"), "{table}.{column}: {plan}");
        }
    }
}
