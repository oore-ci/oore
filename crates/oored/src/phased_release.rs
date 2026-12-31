//! Completes an App Store phased release early when Apple's hang rate and
//! launch time for the version being rolled out are within the limits of its
//! release's `phased_release_policy`.
//!
//! Off unless the release carries a policy. Anything short of a clear
//! "healthy" leaves Apple's schedule alone and records why.

use oore_contract::{PhasedReleasePolicy, Release, ReleaseState, ReleaseStore};
use serde_json::Value;
use sqlx::SqlitePool;
use tracing::{info, warn};

use crate::app_store_connect::{AscApi, AscError, AscResult};
use crate::release_freezes::active_freeze;
use crate::releases::{
    self, MAX_REASON_LEN, ReleaseActor, ReleaseChange, ReleaseDeps, ReleaseError,
};
use crate::util::now_unix;

/// What the policy needs to know about the release at Apple.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PhasedVersion<'a> {
    pub app_id: &'a str,
    pub version_id: &'a str,
    /// The version string users see, which names the version in the metrics.
    pub version: &'a str,
}

/// A metric the policy limits, as Apple's Xcode metrics document names it.
struct Metric {
    category: &'static str,
    identifier: &'static str,
    label: &'static str,
    /// The unit the limit is in, then other spellings of it.
    units: &'static [&'static str],
}

const HANG_RATE: Metric = Metric {
    category: "HANG",
    identifier: "hangrate",
    label: "hang rate",
    units: &["s/hr", "s/h", "seconds/hour", "seconds per hour"],
};
const LAUNCH_TIME: Metric = Metric {
    category: "LAUNCH",
    identifier: "launchtime",
    label: "launch time",
    units: &["ms", "milliseconds"],
};

/// The one entry of `items` that matches. None or several is not an answer.
fn only(items: &Value, matches: impl Fn(&Value) -> bool) -> Option<&Value> {
    let mut found = items.as_array()?.iter().filter(|item| matches(item));
    let first = found.next()?;
    found.next().is_none().then_some(first)
}

fn text_is(value: &Value, expected: &str) -> bool {
    value
        .as_str()
        .is_some_and(|text| text.eq_ignore_ascii_case(expected))
}

/// The typical (50th percentile) figure over all iPhones for exactly
/// `version`. Unlike the Home dashboard's reading, nothing stands in for a
/// missing figure: not another version, device group or percentile.
fn version_metric(document: &Value, metric: &Metric, version: &str) -> Result<f64, String> {
    let label = metric.label;
    let missing = || format!("Apple has no {label} for version {version} yet");
    let entry = only(&document["productData"], |product| {
        text_is(&product["platform"], "ios")
    })
    .and_then(|product| {
        only(&product["metricCategories"], |category| {
            text_is(&category["identifier"], metric.category)
        })
    })
    .and_then(|category| {
        only(&category["metrics"], |entry| {
            text_is(&entry["identifier"], metric.identifier)
        })
    })
    .ok_or_else(missing)?;
    let point = only(&entry["datasets"], |dataset| {
        let criteria = &dataset["filterCriteria"];
        text_is(&criteria["device"], "all_iphones")
            && (text_is(&criteria["percentile"], "percentile.fifty")
                || text_is(&criteria["percentile"], "fifty"))
    })
    .and_then(|dataset| {
        only(&dataset["points"], |point| {
            point["version"].as_str() == Some(version)
        })
    })
    .ok_or_else(missing)?;
    let unit = &entry["unit"];
    let known_unit = metric
        .units
        .iter()
        .any(|known| text_is(&unit["identifier"], known) || text_is(&unit["displayName"], known));
    if !known_unit {
        return Err(format!(
            "Apple reports {label} in a unit Oore does not know"
        ));
    }
    let value = point["value"]
        .as_f64()
        .filter(|value| value.is_finite() && *value >= 0.0)
        .ok_or_else(missing)?;
    // Apple's own uncertainty counts against the version.
    let margin = match &point["errorMargin"] {
        Value::Null => 0.0,
        margin => margin
            .as_f64()
            .filter(|margin| margin.is_finite() && *margin >= 0.0)
            .ok_or_else(missing)?,
    };
    Ok(value + margin)
}

/// `Ok` describes the healthy figures; `Err` says why they are not a yes.
fn judge(document: &Value, policy: &PhasedReleasePolicy, version: &str) -> Result<String, String> {
    let mut figures = Vec::new();
    for (metric, limit) in [
        (HANG_RATE, policy.max_hang_rate),
        (LAUNCH_TIME, policy.max_launch_time_ms),
    ] {
        let value = version_metric(document, &metric, version)?;
        let (label, unit) = (metric.label, metric.units[0]);
        // Written so that a limit that is not a number never passes.
        if value <= limit {
            figures.push(format!("{label} {value:.1} {unit} (limit {limit:.1})"));
        } else {
            return Err(format!(
                "{label} of version {version} is {value:.1} {unit}, over the limit of {limit:.1}"
            ));
        }
    }
    Ok(figures.join(", "))
}

/// Whether Apple's phased release may be completed early on `day`.
fn phase_allows(state: &str, day: Option<i64>, min_day: i64) -> Result<i64, String> {
    match (state, day) {
        ("ACTIVE", Some(day)) if day >= 7 => {
            Err("Apple's last phase already reaches everyone".to_string())
        }
        ("ACTIVE", Some(day)) if day >= min_day => Ok(day),
        ("ACTIVE", Some(day)) => Err(format!(
            "on day {day}; the policy waits until day {min_day}"
        )),
        ("ACTIVE", None) => Err("Apple did not say which day the phased release is on".to_string()),
        ("PAUSED", _) => Err("the phased release is paused".to_string()),
        ("INACTIVE", _) => Err("the phased release has not started".to_string()),
        ("COMPLETE", _) => Err("the phased release is already complete".to_string()),
        _ => Err("Apple reports a phased release state Oore does not know".to_string()),
    }
}

async fn freeze_hold(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Option<String>> {
    Ok(active_freeze(pool, project_id)
        .await?
        .map(|freeze| format!("releases are frozen: {}", freeze.reason)))
}

/// Tells Apple to release to everyone, after reading its state once more.
/// Runs under the release's lock, so it happens once.
pub(crate) async fn complete_at_apple(
    pool: &SqlitePool,
    asc: &impl AscApi,
    release: &Release,
    version_id: &str,
    min_day: i64,
) -> anyhow::Result<()> {
    let phased = asc
        .phased_release(version_id)
        .await
        .map_err(|error| anyhow::anyhow!(error.0))?
        .ok_or_else(|| anyhow::anyhow!("this version does not use phased release"))?;
    phase_allows(&phased.state, phased.current_day_number, min_day).map_err(anyhow::Error::msg)?;
    if let Some(hold) = freeze_hold(pool, &release.project_id).await? {
        anyhow::bail!(hold);
    }
    set_state(asc, version_id, &phased.id, "COMPLETE")
        .await
        .map_err(|error| anyhow::anyhow!(error.0))
}

/// Sets the phased release to `state`. An error is one only if Apple does not
/// have it there now: the answer may be lost on the way.
pub(crate) async fn set_state(
    asc: &impl AscApi,
    version_id: &str,
    phased_id: &str,
    state: &str,
) -> AscResult<()> {
    let Err(error) = asc.set_phased_release_state(phased_id, state).await else {
        return Ok(());
    };
    match asc.phased_release(version_id).await {
        Ok(Some(phased)) if phased.state == state => Ok(()),
        _ => Err(error),
    }
}

/// Everything short of the change itself: `Ok` is the day and the figures.
async fn check(
    pool: &SqlitePool,
    asc: &impl AscApi,
    release: &Release,
    policy: &PhasedReleasePolicy,
    at_apple: PhasedVersion<'_>,
) -> anyhow::Result<Result<(i64, String), String>> {
    let failed = |error: AscError| format!("App Store Connect could not be read: {}", error.0);
    if release.awaiting_approval {
        return Ok(Err("the release is waiting for approval".to_string()));
    }
    if let Some(hold) = freeze_hold(pool, &release.project_id).await? {
        return Ok(Err(hold));
    }
    let phased = match asc.phased_release(at_apple.version_id).await {
        Ok(Some(phased)) => phased,
        Ok(None) => return Ok(Err("this version does not use phased release".to_string())),
        Err(error) => return Ok(Err(failed(error))),
    };
    let day = match phase_allows(&phased.state, phased.current_day_number, policy.min_day) {
        Ok(day) => day,
        Err(hold) => return Ok(Err(hold)),
    };
    // The metrics name versions only by their string, so the version Apple
    // rolls out must be live and carry exactly that string.
    match asc.version_by_id(at_apple.version_id).await {
        Ok(live)
            if live.version_string.as_deref() == Some(at_apple.version)
                && matches!(
                    live.state.as_deref(),
                    Some("READY_FOR_SALE" | "READY_FOR_DISTRIBUTION")
                ) => {}
        Ok(_) => {
            return Ok(Err(format!(
                "Apple does not show {} as the live version",
                at_apple.version
            )));
        }
        Err(error) => return Ok(Err(failed(error))),
    }
    // Read now rather than from the dashboard's copy, which can be hours old.
    let document = match asc.perf_power_metrics(at_apple.app_id).await {
        Ok(document) => document,
        Err(error) => return Ok(Err(failed(error))),
    };
    Ok(judge(&document, policy, at_apple.version).map(|figures| (day, figures)))
}

async fn save_note(pool: &SqlitePool, release_id: &str, note: Option<&str>) -> sqlx::Result<()> {
    sqlx::query("UPDATE app_store_release_links SET phased_policy_note = ?1 WHERE release_id = ?2")
        .bind(note)
        .bind(release_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// One look at a live release: completes its phased release when the policy
/// allows it, otherwise records why not. Returns whether it completed it.
pub(crate) async fn consider(
    deps: ReleaseDeps<'_>,
    asc: &impl AscApi,
    release_id: &str,
    at_apple: PhasedVersion<'_>,
) -> anyhow::Result<bool> {
    let release = releases::load_release(deps.pool, release_id)
        .await
        .map_err(|error| anyhow::anyhow!("{error:?}"))?;
    let Some(policy) = release.policy.phased_release_policy.clone() else {
        return Ok(false);
    };
    if release.store != ReleaseStore::AppStore || release.state != ReleaseState::Rolling {
        // A pause explains itself.
        save_note(deps.pool, release_id, None).await?;
        return Ok(false);
    }
    // A policy that would not be accepted today never acts.
    let checked = match policy.validate() {
        Ok(()) => check(deps.pool, asc, &release, &policy, at_apple).await?,
        Err(error) => Err(error),
    };
    let hold = match checked {
        Err(hold) => hold,
        Ok((day, figures)) => {
            let reason = format!("Released to everyone early on day {day} of 7: {figures}");
            let change = ReleaseChange {
                expect: Some((ReleaseState::Rolling, release.rollout_fraction)),
                phased_min_day: Some(policy.min_day),
                ..ReleaseChange::new(ReleaseState::Complete, "release_phased_completed_early")
            };
            match releases::transition_release(
                deps,
                release_id,
                change,
                &ReleaseActor::System,
                Some(&reason),
            )
            .await
            {
                Ok(_) => {
                    info!(release_id, day, "phased release completed early");
                    save_note(deps.pool, release_id, None).await?;
                    return Ok(true);
                }
                // Someone or another pass changed it first.
                Err(ReleaseError::Conflict(_)) => return Ok(false),
                Err(ReleaseError::Store(error)) => {
                    warn!(release_id, error = %error, "phased release not completed early");
                    format!("Apple was not changed: {error:#}")
                }
                Err(error) => anyhow::bail!("failed to complete the phased release: {error:?}"),
            }
        }
    };
    let note: String = hold.chars().take(MAX_REASON_LEN).collect();
    save_note(deps.pool, release_id, Some(&note)).await?;
    Ok(false)
}

/// Remembers Apple's phased release as a poll read it.
pub(crate) async fn save_reading(
    pool: &SqlitePool,
    release_id: &str,
    state: Option<&str>,
    day: Option<i64>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE app_store_release_links \
         SET phased_state = ?1, phased_day = ?2, phased_read_at = ?3 WHERE release_id = ?4",
    )
    .bind(state)
    .bind(day)
    .bind(now_unix())
    .bind(release_id)
    .execute(pool)
    .await?;
    Ok(())
}
