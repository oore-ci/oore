//! Store version checks that run before an upload, so a build whose version
//! code the store would reject fails early with both numbers in the message.

use std::collections::BTreeSet;
use std::path::Path;

use oore_google_play::{PlayEdits, TrackState};

/// Version codes Google Play already holds for one app.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PlayVersionCodes {
    /// Highest version code in any release on the target track.
    pub track_highest: Option<i64>,
    /// Every version code uploaded to the app, on any track or none.
    pub used: BTreeSet<i64>,
}

fn collect_version_codes(tracks: &[TrackState], bundles: &[i64], track: &str) -> PlayVersionCodes {
    let mut codes = PlayVersionCodes {
        track_highest: None,
        used: bundles.iter().copied().collect(),
    };
    for entry in tracks {
        for release in &entry.releases {
            codes.used.extend(&release.version_codes);
            if entry.track == track {
                codes.track_highest = codes
                    .track_highest
                    .max(release.version_codes.iter().copied().max());
            }
        }
    }
    codes
}

/// Reads the version codes Google Play holds for `package_name` through a
/// throwaway edit, which is deleted afterwards and never committed.
pub async fn fetch_play_version_codes(
    client: &reqwest::Client,
    access_token: &str,
    package_name: &str,
    track: &str,
) -> anyhow::Result<PlayVersionCodes> {
    read_version_codes(
        PlayEdits::insert(client, access_token, package_name).await?,
        track,
    )
    .await
}

async fn read_version_codes(edit: PlayEdits<'_>, track: &str) -> anyhow::Result<PlayVersionCodes> {
    let read = async {
        Ok(collect_version_codes(
            &edit.list_tracks().await?,
            &edit.list_bundles().await?,
            track,
        ))
    }
    .await;
    // The edit only existed to read state; leaving it open would block the
    // next edit's commit, so delete it whether or not the reads succeeded.
    let _ = edit.delete().await;
    read
}

/// Where a build's store version code came from, which decides how to fix
/// a code the store refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionNumbering {
    /// The number after `+` in `pubspec.yaml`, bumped in a commit for each
    /// store release. QA builds of one release can share it.
    Pubspec,
    /// `OORE_VERSION_CODE`: Oore's build counter plus `build_number_offset`,
    /// passed to Flutter with `--build-number`.
    OoreCounter,
}

impl VersionNumbering {
    /// The pubspec when the built code is pubspec's `+N`, else Oore's
    /// counter.
    pub fn of(version_code: i64, pubspec_build_number: Option<i64>) -> Self {
        if pubspec_build_number == Some(version_code) {
            Self::Pubspec
        } else {
            Self::OoreCounter
        }
    }

    /// `of` with the workspace's `pubspec.yaml`.
    pub fn in_workspace(workspace: &Path, version_code: i64) -> Self {
        Self::of(version_code, read_pubspec_build_number(workspace))
    }

    fn fix(self, version_code: i64, at_least: i64, what: &str) -> String {
        match self {
            Self::Pubspec => {
                format!("Bump the +N in pubspec.yaml to {at_least} or higher and commit it.")
            }
            Self::OoreCounter => format!(
                "Raise build_number_offset by at least {} so this build gets {what} OORE_VERSION_CODE.",
                at_least - version_code
            ),
        }
    }
}

/// The build number from `pubspec.yaml` (`version: 1.4.0+12` gives 12).
pub fn pubspec_build_number(raw: &str) -> Option<i64> {
    let (_, number) = crate::pubspec_version_raw(raw)?.split_once('+')?;
    number
        .trim()
        .parse()
        .ok()
        .filter(|number: &i64| *number > 0)
}

/// `pubspec_build_number` of the workspace root's `pubspec.yaml`.
pub fn read_pubspec_build_number(workspace: &Path) -> Option<i64> {
    pubspec_build_number(&std::fs::read_to_string(workspace.join("pubspec.yaml")).ok()?)
}

/// Fails when Google Play would reject `version_code` on `track`: when the
/// code was already uploaded, or is not above the track's highest release.
/// The message says how to fix it for the way the build is numbered.
pub fn ensure_play_version_code(
    version_code: i64,
    store: &PlayVersionCodes,
    track: &str,
    numbering: VersionNumbering,
) -> anyhow::Result<()> {
    if let Some(highest) = store.track_highest
        && version_code <= highest
    {
        anyhow::bail!(
            "Version code {version_code} is not higher than {highest}, the highest version code on the Google Play {track} track. {}",
            numbering.fix(version_code, highest + 1, "a higher")
        );
    }
    if store.used.contains(&version_code) {
        let highest_used = store.used.last().copied().unwrap_or(version_code);
        anyhow::bail!(
            "Version code {version_code} was already uploaded to Google Play (highest uploaded is {highest_used}). {}",
            numbering.fix(version_code, highest_used + 1, "an unused")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OORE: VersionNumbering = VersionNumbering::OoreCounter;
    const PUBSPEC: VersionNumbering = VersionNumbering::Pubspec;

    #[test]
    fn reads_the_pubspec_build_number() {
        assert_eq!(
            pubspec_build_number("name: app\nversion: 2.5.1+12\n"),
            Some(12)
        );
        assert_eq!(pubspec_build_number("version: \"2.5.1+7\" # QA\n"), Some(7));
        assert_eq!(pubspec_build_number("version: 2.5.1\n"), None);
        assert_eq!(
            pubspec_build_number("dependencies:\n  version: 1.0.0+3\n"),
            None
        );
    }

    #[test]
    fn numbering_follows_where_the_code_came_from() {
        assert_eq!(VersionNumbering::of(12, Some(12)), PUBSPEC);
        assert_eq!(VersionNumbering::of(147, Some(12)), OORE);
        assert_eq!(VersionNumbering::of(147, None), OORE);
    }

    #[test]
    fn pubspec_numbered_builds_are_told_to_bump_pubspec() {
        let error = ensure_play_version_code(12, &codes("production"), "production", PUBSPEC)
            .unwrap_err()
            .to_string();
        assert!(error.contains("pubspec.yaml"), "{error}");
        assert!(error.contains("to 132 or higher"), "{error}");
        assert!(!error.contains("build_number_offset"), "{error}");
    }

    fn codes(track: &str) -> PlayVersionCodes {
        let tracks: Vec<TrackState> = serde_json::from_value(serde_json::json!([
                {"track": "production", "releases": [
                    {"status": "completed", "versionCodes": ["120"]},
                    {"status": "inProgress", "versionCodes": ["130", "131"]}
                ]},
                {"track": "internal", "releases": [{"status": "draft", "versionCodes": ["150"]}]},
                {"track": "beta"}
        ]))
        .unwrap();
        collect_version_codes(&tracks, &[140, 150], track)
    }

    #[test]
    fn reads_target_track_highest_and_every_used_code() {
        let production = codes("production");
        assert_eq!(production.track_highest, Some(131));
        assert_eq!(
            production.used.iter().copied().collect::<Vec<_>>(),
            [120, 130, 131, 140, 150]
        );
        assert_eq!(codes("beta").track_highest, None);
    }

    #[test]
    fn rejects_codes_not_above_the_target_track_naming_both_numbers() {
        let error = ensure_play_version_code(42, &codes("production"), "production", OORE)
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Version code 42 is not higher than 131"),
            "{error}"
        );
        assert!(error.contains("by at least 90"), "{error}");
        assert!(ensure_play_version_code(131, &codes("production"), "production", OORE).is_err());
    }

    #[test]
    fn rejects_codes_already_uploaded_elsewhere() {
        let error = ensure_play_version_code(140, &codes("production"), "production", OORE)
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("Version code 140 was already uploaded"),
            "{error}"
        );
        assert!(error.contains("highest uploaded is 150"), "{error}");
    }

    #[test]
    fn accepts_unused_codes_above_the_track() {
        ensure_play_version_code(135, &codes("production"), "production", OORE).unwrap();
        ensure_play_version_code(1, &PlayVersionCodes::default(), "internal", PUBSPEC).unwrap();
    }

    #[tokio::test]
    async fn fetch_reads_through_a_deleted_edit() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..4 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 4096];
                let n = socket.read(&mut buf).await.unwrap();
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let line = head.lines().next().unwrap().to_string();
                assert!(head.contains("authorization: Bearer token"), "{head}");
                let body = if line.starts_with("POST") {
                    r#"{"id":"e1"}"#
                } else if line.contains("/tracks") {
                    r#"{"tracks":[{"track":"production","releases":[{"status":"completed","versionCodes":["7"]}]}]}"#
                } else if line.contains("/bundles") {
                    r#"{"bundles":[{"versionCode":9}]}"#
                } else {
                    ""
                };
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                requests.push(line);
            }
            requests
        });

        let client = reqwest::Client::new();
        let edit = PlayEdits::insert_at(&client, &base, &base, "token", "com.example")
            .await
            .unwrap();
        let codes = read_version_codes(edit, "production").await.unwrap();
        assert_eq!(codes.track_highest, Some(7));
        assert_eq!(codes.used.iter().copied().collect::<Vec<_>>(), [7, 9]);

        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("POST /com.example/edits "));
        assert!(requests[1].starts_with("GET /com.example/edits/e1/tracks "));
        assert!(requests[2].starts_with("GET /com.example/edits/e1/bundles "));
        assert!(requests[3].starts_with("DELETE /com.example/edits/e1 "));
    }

    #[tokio::test]
    async fn fetch_failure_carries_googles_error_message() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            let body = r#"{"error":{"code":403,"message":"The caller does not have permission","status":"PERMISSION_DENIED"}}"#;
            let response = format!(
                "HTTP/1.1 403 Forbidden\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let client = reqwest::Client::new();
        let error = PlayEdits::insert_at(&client, &base, &base, "token", "com.example")
            .await
            .err()
            .unwrap()
            .to_string();
        server.await.unwrap();
        assert!(
            error.starts_with(
                "Google Play could not open an edit (403 Forbidden): The caller does not have permission"
            ),
            "{error}"
        );
        assert!(error.contains("Users and permissions"), "{error}");
    }
}
