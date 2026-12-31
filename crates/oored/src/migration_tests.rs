//! No migration may lose what an instance already stores.
//!
//! SQLite cannot change a constraint in place, so a migration copies the table
//! and drops the old one. With foreign keys on, that drop deletes every row
//! that refers to the table. `PRAGMA foreign_keys=OFF` does nothing inside the
//! transaction sqlx opens, unless the migration starts with
//! `-- no-transaction` and opens its own, as 068 and 091 do.

use std::collections::BTreeMap;

use sqlx::{AssertSqlSafe, Row, SqlitePool};

/// What shipped migrations delete by dropping a table without that care.
/// Their checksums are recorded, so they cannot be corrected. A new migration
/// must never need a line here.
const KNOWN_LOSSES: [(i64, &str); 6] = [
    (16, "integration_credentials"),
    (16, "integration_installations"),
    (16, "integration_repositories"),
    (16, "integration_webhooks"),
    (26, "notification_deliveries"),
    (46, "notification_deliveries"),
];

struct Column {
    name: String,
    kind: String,
    default: Option<String>,
}

async fn strings(pool: &SqlitePool, sql: String) -> Vec<String> {
    sqlx::query_scalar(AssertSqlSafe(sql))
        .fetch_all(pool)
        .await
        .unwrap()
}

async fn columns(pool: &SqlitePool, table: &str) -> Vec<Column> {
    sqlx::query(AssertSqlSafe(format!(
        "SELECT name, type, dflt_value FROM pragma_table_info('{table}')"
    )))
    .fetch_all(pool)
    .await
    .unwrap()
    .iter()
    .map(|row| Column {
        name: row.get("name"),
        kind: row.get("type"),
        default: row.get("dflt_value"),
    })
    .collect()
}

async fn names(pool: &SqlitePool, table: &str) -> Vec<String> {
    let columns = columns(pool, table).await;
    columns.into_iter().map(|column| column.name).collect()
}

/// Puts a row in every empty table. Every id and every reference is 'x', so
/// the rows refer to each other, and no value is its column's default, so a
/// column that a copy forgets shows.
async fn fill_empty_tables(pool: &SqlitePool, tables: &[String]) {
    let run = async |sql: String| {
        let done = sqlx::query(AssertSqlSafe(sql.clone())).execute(pool).await;
        done.unwrap_or_else(|error| panic!("{sql}: {error}"));
    };
    run("PRAGMA foreign_keys = OFF".into()).await;
    // Checks name each table's allowed values, which do not matter here.
    run("PRAGMA ignore_check_constraints = ON".into()).await;
    for table in tables {
        let (mut names, mut values) = (Vec::new(), Vec::new());
        for column in columns(pool, table).await {
            values.push(match (column.kind.as_str(), column.default.as_deref()) {
                (_, Some("'{}'")) => "'{\"x\":7}'",
                (_, Some("'[]'")) => "'[7]'",
                ("INTEGER" | "REAL", _) => "7",
                _ => "'x'",
            });
            names.push(column.name);
        }
        run(format!(
            "INSERT INTO \"{table}\" ({}) SELECT {} WHERE NOT EXISTS (SELECT 1 FROM \"{table}\")",
            names.join(", "),
            values.join(", ")
        ))
        .await;
    }
    run("PRAGMA foreign_keys = ON".into()).await;
    let dangling = "SELECT \"table\" || ' to ' || parent FROM pragma_foreign_key_check";
    assert_eq!(strings(pool, dangling.into()).await, [""; 0]);
}

async fn tables(pool: &SqlitePool) -> Vec<String> {
    strings(
        pool,
        "SELECT name FROM sqlite_schema WHERE type = 'table' \
         AND name NOT LIKE 'sqlite_%' AND name <> '_sqlx_migrations'"
            .into(),
    )
    .await
}

async fn rows(pool: &SqlitePool, table: &str, columns: &[String]) -> Vec<String> {
    let quoted: Vec<String> = columns
        .iter()
        .map(|name| format!("'{name}=' || quote({name})"))
        .collect();
    let row = if quoted.is_empty() {
        "'row'".to_string()
    } else {
        quoted.join(" || ' ' || ")
    };
    strings(pool, format!("SELECT {row} FROM \"{table}\" ORDER BY 1")).await
}

#[tokio::test]
async fn no_migration_loses_stored_rows() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let migrator = &crate::store::MIGRATOR;
    let mut lost = Vec::new();

    for migration in migrator.iter() {
        let version = migration.version;
        let sql = migration.sql.as_str().to_lowercase().replace('"', "");
        if !sql.contains("drop table") && !sql.contains("delete from") {
            continue;
        }
        // The state of an instance on the release before this migration.
        migrator.run_to(version - 1, &pool).await.unwrap();
        let before = tables(&pool).await;
        fill_empty_tables(&pool, &before).await;
        if version == 16 {
            // It stops with an error, and loses nothing, once an app or a
            // build refers to what an integration brought in.
            for unlink in [
                "UPDATE projects SET repository_id = NULL",
                "UPDATE builds SET webhook_id = NULL",
            ] {
                sqlx::query(unlink).execute(&pool).await.unwrap();
            }
        }
        let mut stored = BTreeMap::new();
        for table in &before {
            let names = names(&pool, table).await;
            stored.insert(table, (rows(&pool, table, &names).await, names));
        }

        migrator
            .run_to(version, &pool)
            .await
            .unwrap_or_else(|error| panic!("migration {version}: {error}"));

        let after = tables(&pool).await;
        for (table, (rows_before, columns)) in stored {
            let left = if after.contains(table) {
                names(&pool, table).await
            } else {
                Vec::new()
            };
            if !columns.iter().all(|column| left.contains(column)) {
                lost.push((version, table.clone()));
                continue;
            }
            // A copy must hold every value, and leave the references to it.
            let kept = if sql.contains(" rename to ") {
                rows(&pool, table, &columns).await == rows_before
            } else {
                rows(&pool, table, &[]).await.len() >= rows_before.len()
            };
            if !kept {
                lost.push((version, table.clone()));
            }
        }
    }

    let known = KNOWN_LOSSES.map(|(version, table)| (version, table.to_string()));
    assert_eq!(lost, known);
}
