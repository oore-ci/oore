//! How many devices have each version of a Google Play app installed. Play
//! says so only in the monthly reports of the developer account's bucket,
//! which the app's Google Play connection names.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use chrono::{Months, NaiveDate, Utc};
use oore_contract::{StoreInstalls, StoreProblem, StoreProblemCode, StoreVersionInstalls};
use oore_google_play::InstallDays;
use sqlx::SqlitePool;
use tracing::{error, warn};

use crate::AppState;
use crate::store_vitals::version_names;

const SHOWN_DAYS: usize = 14;
const MAX_VERSIONS: usize = 20;
/// Less than a store read may take, so slow reports never cost the vitals.
const READ_LIMIT: Duration = Duration::from_secs(30);

/// The newest days of a report, for the versions most devices have.
fn summary(days: &InstallDays, names: &HashMap<i64, String>) -> StoreInstalls {
    let mut shown: Vec<_> = days.iter().rev().take(SHOWN_DAYS).collect();
    shown.reverse();
    let Some((_, latest)) = shown.last() else {
        return StoreInstalls::default();
    };
    let totals: Vec<i64> = shown.iter().map(|(_, day)| day.values().sum()).collect();
    let mut most: Vec<_> = latest.iter().filter(|(_, devices)| **devices > 0).collect();
    most.sort_by_key(|(code, devices)| Reverse((**devices, **code)));
    let mut kept: BTreeSet<i64> = most
        .iter()
        .take(MAX_VERSIONS)
        .map(|(code, _)| **code)
        .collect();
    kept.extend(most.iter().map(|(code, _)| **code).max());
    StoreInstalls {
        days: shown.iter().map(|(day, _)| day.to_string()).collect(),
        devices: totals.last().copied(),
        versions: kept
            .into_iter()
            .rev()
            .map(|code| StoreVersionInstalls {
                version_code: code,
                version_name: names.get(&code).cloned(),
                devices: latest[&code],
                shares: shown
                    .iter()
                    .zip(&totals)
                    .map(|((_, day), total)| {
                        let devices = *day.get(&code)?;
                        (*total > 0).then_some(devices as f64 / *total as f64)
                    })
                    .collect(),
            })
            .collect(),
        problem: None,
    }
}

/// The bucket to read for `package`. It belongs to the account of the package
/// the connection names, and an app may have released another one before.
async fn bucket(
    pool: &SqlitePool,
    project_id: &str,
    package: &str,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar(
        "SELECT reports_bucket FROM project_store_connections \
         WHERE project_id = ?1 AND store = 'google_play' AND reports_bucket IS NOT NULL \
           AND COALESCE(app_identifier, ?2) = ?2",
    )
    .bind(project_id)
    .bind(package)
    .fetch_optional(pool)
    .await
}

async fn read(
    state: &AppState,
    http: &reqwest::Client,
    project_id: &str,
    pipeline_id: &str,
    package: &str,
    bucket: &str,
) -> anyhow::Result<StoreInstalls> {
    let (service_account, _) = crate::release_store::play_service_account(
        &state.db,
        &state.encryption_key,
        project_id,
        pipeline_id,
    )
    .await?;
    let today = Utc::now().date_naive();
    let days = crate::google_tokens::with_token(
        http,
        &service_account,
        oore_google_play::REPORTS_SCOPE,
        |token| async move {
            oore_google_play::installs_by_version(http, &token, bucket, package, today).await
        },
    )
    .await?;
    let names = version_names(&state.db, project_id).await?;
    Ok(summary(&days, &names))
}

/// Forgets the numbers of a bucket the app no longer names.
pub(crate) async fn forget(pool: &SqlitePool, project_id: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE store_app_vitals SET installs_json = NULL \
         WHERE project_id = ?1 AND store = 'google_play'",
    )
    .bind(project_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Keeps what a read of `from` found, unless the app names another bucket or
/// package by now. `None` is an app without a bucket.
async fn record(
    pool: &SqlitePool,
    project_id: &str,
    package: &str,
    from: Option<&str>,
    found: Option<&StoreInstalls>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE store_app_vitals SET installs_json = ?1 \
         WHERE project_id = ?2 AND store = 'google_play' AND app_identifier = ?3 \
           AND (?4 IS NULL OR ?4 = (SELECT reports_bucket FROM project_store_connections \
                WHERE project_id = ?2 AND store = 'google_play' \
                  AND COALESCE(app_identifier, ?3) = ?3))",
    )
    .bind(found.and_then(|found| serde_json::to_string(found).ok()))
    .bind(project_id)
    .bind(package)
    .bind(from)
    .execute(pool)
    .await?;
    Ok(())
}

async fn last(pool: &SqlitePool, project_id: &str, package: &str) -> StoreInstalls {
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT installs_json FROM store_app_vitals \
         WHERE project_id = ?1 AND store = 'google_play' AND app_identifier = ?2",
    )
    .bind(project_id)
    .bind(package)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .flatten();
    raw.and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

/// Whether the connection leaves open which of several packages it is for.
/// They may use the same version codes, so their numbers would mix.
async fn unclear_package(pool: &SqlitePool, project_id: &str) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM store_app_vitals \
                 WHERE project_id = ?1 AND store = 'google_play') > 1 \
           AND EXISTS (SELECT 1 FROM project_store_connections \
                       WHERE project_id = ?1 AND store = 'google_play' AND app_identifier IS NULL)",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await
}

/// What to keep: the read, unless it lost a day the last one had. Then a file
/// went missing or lost its rows, and the last numbers are the better ones.
/// The files a read opens on `today` start with the month before.
fn newer(
    found: StoreInstalls,
    last: &StoreInstalls,
    today: NaiveDate,
) -> anyhow::Result<StoreInstalls> {
    let from = (today - Months::new(1)).format("%Y-%m-01").to_string();
    // Days are ISO dates, which sort as text. Older ones than the first shown
    // may only have made room for new ones.
    let full = found.days.len() >= SHOWN_DAYS;
    let lost =
        last.days.iter().rev().find(|day| {
            **day >= from && !found.days.contains(day) && !(full && **day < found.days[0])
        });
    if let Some(day) = lost {
        anyhow::bail!("the install reports no longer have {day}, which they had before");
    }
    Ok(found)
}

/// Reads an app's reports and keeps the result. A failed read keeps the last
/// numbers and says why they are old.
pub(crate) async fn refresh(
    state: &AppState,
    http: &reqwest::Client,
    project_id: &str,
    pipeline_id: &str,
    package: &str,
) {
    let kept = async {
        let Some(bucket) = bucket(&state.db, project_id, package).await? else {
            return record(&state.db, project_id, package, None, None).await;
        };
        if unclear_package(&state.db, project_id).await? {
            let found = StoreInstalls {
                problem: Some(StoreProblem {
                    code: StoreProblemCode::Other,
                    message: "Name the package in the Google Play connection".to_string(),
                    detail: None,
                    account: None,
                    fix_url: None,
                }),
                ..StoreInstalls::default()
            };
            return record(&state.db, project_id, package, Some(&bucket), Some(&found)).await;
        }
        let last = last(&state.db, project_id, package).await;
        let read = read(state, http, project_id, pipeline_id, package, &bucket);
        let read = tokio::time::timeout(READ_LIMIT, read)
            .await
            .unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "Google Play did not send the reports within {} seconds",
                    READ_LIMIT.as_secs()
                ))
            });
        let found = match read.and_then(|found| newer(found, &last, Utc::now().date_naive())) {
            Ok(found) => found,
            Err(error) => {
                warn!(%error, project_id, app = %package, "Google Play install reports could not be read");
                let account =
                    crate::release_store::play_account(state, project_id, pipeline_id).await;
                let problem = crate::store_problem::explain_reports(account, &error);
                // The numbers are days old anyway: a missed read is no news.
                if problem.code == StoreProblemCode::Unavailable && !last.days.is_empty() {
                    return Ok(());
                }
                StoreInstalls {
                    problem: Some(problem),
                    ..last
                }
            }
        };
        record(&state.db, project_id, package, Some(&bucket), Some(&found)).await
    };
    if let Err(error) = kept.await {
        error!(%error, project_id, app = %package, "failed to keep Google Play installs");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn day(day: u32, versions: &[(i64, i64)]) -> (chrono::NaiveDate, BTreeMap<i64, i64>) {
        (
            chrono::NaiveDate::from_ymd_opt(2026, 12, day).unwrap(),
            versions.iter().copied().collect(),
        )
    }

    #[test]
    fn a_new_version_that_few_have_is_listed_beside_the_most_installed() {
        let mut versions: Vec<(i64, i64)> = (1..=30).map(|code| (code, 1000 - code)).collect();
        versions.push((31, 1));
        versions.push((32, 0));
        let found = summary(&InstallDays::from([day(1, &versions)]), &HashMap::new());
        let codes: Vec<i64> = found.versions.iter().map(|of| of.version_code).collect();
        // 31 is the newest anyone has. Nobody has 32.
        assert_eq!(codes[0], 31);
        assert_eq!(codes[1..], (1..=20).rev().collect::<Vec<_>>());
        // Those left out still count towards the total.
        let total: i64 = versions.iter().map(|(_, devices)| devices).sum();
        assert_eq!(found.devices, Some(total));
    }

    #[test]
    fn shares_follow_the_days_that_were_counted() {
        let days: InstallDays = (1..=15)
            .map(|at| match at {
                15 => day(at, &[(7, 75), (8, 25)]),
                _ => day(at, &[(7, 100)]),
            })
            .collect();
        let names = HashMap::from([(8, "2.0.0".to_string())]);
        let found = summary(&days, &names);
        assert_eq!(found.days.len(), 14);
        assert_eq!(found.days[0], "2026-12-02");
        let new = &found.versions[0];
        assert_eq!(new.version_name.as_deref(), Some("2.0.0"));
        assert_eq!(new.shares.last(), Some(&Some(0.25)));
        assert!(new.shares[..13].iter().all(Option::is_none));
        assert_eq!(summary(&InstallDays::new(), &names).days.len(), 0);
    }

    #[test]
    fn a_read_that_lost_a_day_does_not_replace_the_last_one() {
        let of = |days: &[&str]| StoreInstalls {
            days: days.iter().map(|day| day.to_string()).collect(),
            ..StoreInstalls::default()
        };
        let keeps = |last: &[&str], found: &[&str], today: &str| {
            newer(of(found), &of(last), today.parse().unwrap()).is_ok()
        };
        let both = ["2026-11-30", "2026-12-01"];
        assert!(keeps(
            &both,
            &["2026-11-30", "2026-12-01", "2026-12-02"],
            "2026-12-05"
        ));
        assert!(keeps(&both, &both, "2026-12-05"));
        assert!(!keeps(&both, &["2026-11-30"], "2026-12-05"));
        assert!(!keeps(&both, &["2026-12-01"], "2026-12-05"));
        // November's file is no longer opened in January.
        assert!(keeps(&both, &["2026-12-01"], "2027-01-31"));
        // Fourteen newer days push the old ones out.
        let days: Vec<String> = (2..=15).map(|day| format!("2026-12-{day:02}")).collect();
        let days: Vec<&str> = days.iter().map(String::as_str).collect();
        assert!(keeps(&both, &days, "2026-12-18"));
        assert!(!keeps(&["2026-12-16"], &days, "2026-12-18"));
    }

    #[tokio::test]
    async fn reports_are_those_of_the_connected_package_and_bucket() {
        let pool = crate::store::test_db::pool_with_sql(&[
            "INSERT INTO users (id, email, oidc_subject, role, created_at, updated_at) \
             VALUES ('u1', 'lead@example.com', 'sub', 'owner', 0, 0)",
            "INSERT INTO projects (id, name, created_by, created_at, updated_at) \
             VALUES ('p1', 'Shop', 'u1', 0, 0)",
            "INSERT INTO pipelines (id, project_id, name, created_at, updated_at) \
             VALUES ('pl1', 'p1', 'android', 0, 0)",
            "INSERT INTO project_store_connections \
               (id, project_id, store, service_account_secret, app_identifier, reports_bucket, \
                created_at, updated_at) \
             VALUES ('c1', 'p1', 'google_play', 'KEY', 'com.new', 'pubsite_prod_2', 0, 0)",
            "INSERT INTO store_app_vitals (project_id, store, app_identifier, pipeline_id) \
             VALUES ('p1', 'google_play', 'com.new', 'pl1')",
        ])
        .await;
        let named = |package| bucket(&pool, "p1", package);
        assert_eq!(
            named("com.new").await.unwrap().as_deref(),
            Some("pubsite_prod_2")
        );
        // A package the app had before may use the same version codes.
        assert_eq!(named("com.old").await.unwrap(), None);

        let found = summary(&InstallDays::from([day(1, &[(7, 3)])]), &HashMap::new());
        let keep = |from| record(&pool, "p1", "com.new", Some(from), Some(&found));
        // A read that began before the bucket changed.
        keep("pubsite_prod_1").await.unwrap();
        assert_eq!(last(&pool, "p1", "com.new").await.devices, None);
        keep("pubsite_prod_2").await.unwrap();
        assert_eq!(last(&pool, "p1", "com.new").await.devices, Some(3));
        // A read of a package the app no longer names.
        let old = |sql| sqlx::query(sql).execute(&pool);
        old("UPDATE project_store_connections SET app_identifier = 'com.other'")
            .await
            .unwrap();
        record(
            &pool,
            "p1",
            "com.new",
            Some("pubsite_prod_2"),
            Some(&StoreInstalls::default()),
        )
        .await
        .unwrap();
        assert_eq!(last(&pool, "p1", "com.new").await.devices, Some(3));
        // One package needs no name, two do.
        old("UPDATE project_store_connections SET app_identifier = NULL")
            .await
            .unwrap();
        assert!(!unclear_package(&pool, "p1").await.unwrap());
        old("INSERT INTO store_app_vitals (project_id, store, app_identifier, pipeline_id) VALUES ('p1', 'google_play', 'com.old', 'pl1')").await.unwrap();
        assert!(unclear_package(&pool, "p1").await.unwrap());

        forget(&pool, "p1").await.unwrap();
        assert_eq!(last(&pool, "p1", "com.new").await.devices, None);
    }
}
