//! How many devices have each version of an app installed, from the monthly
//! reports Google Play keeps in the developer account's Cloud Storage bucket.
//!
//! No API gives these numbers. A report is a CSV file in UTF-16 with a row for
//! each day and version code, three to seven days behind:
//! <https://support.google.com/googleplay/android-developer/answer/6135870>

use std::collections::BTreeMap;

use anyhow::Context;
use chrono::{Datelike, Months, NaiveDate};

use crate::{
    PLAY_ATTEMPTS, PLAY_RETRY_DELAY, PlayApiError, google_error_message, google_origin,
    is_retryable_status,
};

/// Scope for reading the report files.
pub const REPORTS_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_only";

/// A month of an app with a thousand versions in use is about 5 MB.
const MAX_REPORT_BYTES: usize = 32 * 1024 * 1024;

/// The column with the version code.
const VERSION: [&str; 2] = ["app version code", "app version"];
/// Devices that have the app and were online in the last 30 days. The help page
/// calls it "Installs on active devices", and "Active Device Installs" is a
/// name seen in files, which Google does not document. The last one counts devices that
/// were off for longer too, and stands in where a report has nothing better.
const INSTALLED: [&str; 3] = [
    "active device installs",
    "installs on active devices",
    "current device installs",
];

/// Devices by version code, for each day.
pub type InstallDays = BTreeMap<NaiveDate, BTreeMap<i64, i64>>;

/// The bucket in what Play Console copies ("Copy Cloud Storage URI"), such as
/// `gs://pubsite_prod_rev_0123/stats/installs/`, or in the bare name. Only the
/// buckets Google Play makes for reports pass.
pub fn reports_bucket(text: &str) -> Option<&str> {
    let text = text.trim();
    let name = text
        .strip_prefix("gs://")
        .unwrap_or(text)
        .split('/')
        .next()?;
    let account = name.strip_prefix("pubsite_prod_")?;
    let account = account.strip_prefix("rev_").unwrap_or(account);
    let known = (1..=40).contains(&account.len()) && account.bytes().all(|b| b.is_ascii_digit());
    known.then_some(name)
}

/// The install reports of the month of `today` and the one before. The new
/// month's file appears days late, so one of the two is enough.
pub async fn installs_by_version(
    http: &reqwest::Client,
    token: &str,
    bucket: &str,
    package_name: &str,
    today: NaiveDate,
) -> anyhow::Result<InstallDays> {
    // Both names go into the address as they are.
    anyhow::ensure!(
        reports_bucket(bucket) == Some(bucket) && is_package_name(package_name),
        "no install report has this name"
    );
    let before = today - Months::new(1);
    let (now, before) = tokio::join!(
        month(http, token, bucket, package_name, today),
        month(http, token, bucket, package_name, before),
    );
    let days = match (now, before) {
        (Ok(mut now), Ok(mut before)) => {
            before.append(&mut now);
            before
        }
        (Ok(now), Err(error)) if is_missing(&error) => now,
        (Err(error), Ok(before)) if is_missing(&error) => before,
        // Of two failures, the one that says more.
        (Err(now), Err(before)) if is_missing(&now) => return Err(before),
        (Err(error), _) | (_, Err(error)) => return Err(error),
    };
    // A new month may start as a file without rows. Two such files are a
    // format Oore cannot read, or an app nobody has.
    anyhow::ensure!(
        !days.is_empty(),
        "the install report has no rows with a date and a version code"
    );
    Ok(days)
}

fn is_package_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_'))
}

/// Google answers 403 for a missing file to an account that may read files
/// but not list them, so beside a file that opened a 403 is a missing file.
fn is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<PlayApiError>()
        .is_some_and(|error| matches!(error.status.as_u16(), 403 | 404))
}

async fn month(
    http: &reqwest::Client,
    token: &str,
    bucket: &str,
    package_name: &str,
    day: NaiveDate,
) -> anyhow::Result<InstallDays> {
    let origin = google_origin("https://storage.googleapis.com");
    let url = format!(
        "{origin}/storage/v1/b/{bucket}/o/stats%2Finstalls%2Finstalls_{package_name}_{:04}{:02}_app_version.csv?alt=media",
        day.year(),
        day.month()
    );
    let mut attempt = 1;
    let bytes = loop {
        match download(http, token, &url).await {
            Ok(bytes) => break bytes,
            Err(error) if attempt < PLAY_ATTEMPTS && may_pass(&error) => {
                tokio::time::sleep(PLAY_RETRY_DELAY * 2u32.pow(attempt - 1)).await;
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    };
    let days = parse(&decode(&bytes))?;
    let other = days
        .keys()
        .find(|of| (of.year(), of.month()) != (day.year(), day.month()));
    if let Some(other) = other {
        anyhow::bail!(
            "the install report of {} has the day {other}",
            day.format("%Y-%m")
        );
    }
    Ok(days)
}

fn may_pass(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<PlayApiError>() {
        Some(refused) => is_retryable_status(refused.status),
        None => error.chain().any(|cause| cause.is::<reqwest::Error>()),
    }
}

async fn download(http: &reqwest::Client, token: &str, url: &str) -> anyhow::Result<Vec<u8>> {
    let mut response = http
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .context("failed to reach Google Play to read the install report")?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("lost Google Play's install report on the way")?
    {
        anyhow::ensure!(
            bytes.len() + chunk.len() <= MAX_REPORT_BYTES,
            "the install report is larger than {} MB",
            MAX_REPORT_BYTES / 1024 / 1024
        );
        bytes.extend_from_slice(&chunk);
    }
    if status.is_success() {
        return Ok(bytes);
    }
    Err(PlayApiError {
        action: "read the install report".to_string(),
        status,
        message: google_error_message(&String::from_utf8_lossy(&bytes)),
        retry_after: None,
    }
    .into())
}

/// Google writes UTF-16, little end first, with a mark in front. Tools that
/// copy the files often turn them into UTF-8.
fn decode(bytes: &[u8]) -> String {
    let wide = |rest: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| unit(*pair))
            .collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => wide(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => wide(rest, u16::from_be_bytes),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// The cells of a line. A quoted one may hold commas of its own.
fn cells(line: &str) -> Vec<String> {
    let mut quoted = false;
    line.split(|c| {
        quoted ^= c == '"';
        c == ',' && !quoted
    })
    .map(|cell| cell.trim().trim_matches('"').to_string())
    .collect()
}

/// A number of devices, also as "1,234". No app is on more than this many.
fn count(cell: &str) -> Option<i64> {
    let count = cell.replace(',', "").parse().ok()?;
    (0..=100_000_000_000).contains(&count).then_some(count)
}

/// Google adds and moves columns, and says to go by their names. A row that
/// does not read fails the report: without it the total of its day is wrong.
fn parse(text: &str) -> anyhow::Result<InstallDays> {
    let mut lines = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .peekable();
    if lines.peek().is_none() {
        return Ok(InstallDays::new());
    }
    let header: Vec<String> = cells(lines.next().unwrap_or_default())
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let column = |names: &[&str]| {
        names
            .iter()
            .find_map(|name| header.iter().position(|title| title == name))
    };
    let (Some(date), Some(version), Some(installed)) =
        (column(&["date"]), column(&VERSION), column(&INSTALLED))
    else {
        anyhow::bail!(
            "the install report has none of the expected columns: {}",
            header.join(", ").chars().take(300).collect::<String>()
        );
    };
    let mut days = InstallDays::new();
    for line in lines {
        let cells = cells(line);
        let cell = |at: usize| cells.get(at).map(String::as_str).unwrap_or_default();
        // A row without a version code is Google's sum of the rest.
        if cell(version).is_empty() {
            continue;
        }
        let (Some(code), Ok(day), Some(devices)) = (
            count(cell(version)),
            cell(date).parse(),
            count(cell(installed)),
        ) else {
            anyhow::bail!(
                "the install report has a row Oore cannot read: date \"{}\", version \"{}\", devices \"{}\"",
                cell(date).chars().take(40).collect::<String>(),
                cell(version).chars().take(40).collect::<String>(),
                cell(installed).chars().take(40).collect::<String>()
            );
        };
        days.entry(day).or_default().insert(code, devices);
    }
    Ok(days)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_google_plays_own_report_buckets_pass() {
        for (text, bucket) in [
            ("pubsite_prod_rev_0123", Some("pubsite_prod_rev_0123")),
            ("pubsite_prod_5966504", Some("pubsite_prod_5966504")),
            (
                " gs://pubsite_prod_rev_0123/stats/installs/ ",
                Some("pubsite_prod_rev_0123"),
            ),
            ("gs://someone-elses-bucket", None),
            ("pubsite_prod_rev_", None),
            ("pubsite_prod_rev_12a", None),
            ("pubsite_prod_rev_12?x=1", None),
            ("pubsite_prod_rev_12%2F..", None),
            ("https://storage.googleapis.com/pubsite_prod_rev_12", None),
            ("", None),
        ] {
            assert_eq!(reports_bucket(text), bucket, "{text}");
        }
    }

    #[test]
    fn columns_go_by_name_and_other_rows_are_left_out() {
        let days = parse(
            "Uninstall events,App Version Code,Date,Current Device Installs,Active Device Installs\r\n\
             1,70,2026-12-01,900,\"800\"\r\n\
             1,,2026-12-01,990,880\r\n\
             1,71,2026-12-02,20,10\r\n",
        )
        .unwrap();
        let day = |day: &str| &days[&day.parse::<NaiveDate>().unwrap()];
        assert_eq!(day("2026-12-01"), &BTreeMap::from([(70, 800)]));
        assert_eq!(day("2026-12-02"), &BTreeMap::from([(71, 10)]));
        assert_eq!(days.len(), 2);
        let grouped = parse(
            "Date,App Version Code,Daily Device Installs,Active Device Installs\n\
             2026-12-01,70,\"9,876\",\"1,234\"\n",
        )
        .unwrap();
        assert_eq!(
            grouped.into_values().next(),
            Some(BTreeMap::from([(70, 1234)]))
        );
        for row in [
            "12/01/2026,70,1",
            "2026-12-01,70.0,5",
            "2026-12-01,70,-5",
            "2026-12-01,70,",
            "2026-12-01,70,9223372036854775807",
            "2026-12-01,70,99999999999999999999",
        ] {
            let text =
                format!("Date,App Version Code,Active Device Installs\n2026-12-01,71,5\n{row}");
            assert!(parse(&text).is_err(), "{row}");
        }
        assert!(parse("").unwrap().is_empty());
        let odd = parse("Date,Country\n2026-12-01,IN").unwrap_err();
        assert!(odd.to_string().contains("date, country"), "{odd}");
    }

    #[tokio::test]
    async fn a_name_that_leaves_the_report_folder_is_never_asked_for() {
        let day = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        for package in ["", "x/../../b/other/o/file?alt=media#", "a%2Fb", "a.b c"] {
            let http = reqwest::Client::new();
            let error = installs_by_version(&http, "", "pubsite_prod_1", package, day)
                .await
                .unwrap_err();
            assert_eq!(error.to_string(), "no install report has this name");
        }
    }

    #[test]
    fn every_encoding_reads_the_same() {
        let text = "Date,x";
        let le: Vec<u8> = [0xFF, 0xFE]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        let be: Vec<u8> = [0xFE, 0xFF]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_be_bytes))
            .collect();
        for bytes in [le, be, b"\xEF\xBB\xBFDate,x".to_vec(), b"Date,x".to_vec()] {
            assert_eq!(decode(&bytes), text);
        }
    }
}
