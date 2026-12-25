//! Reading a GitHub repository from one list of its files must find what
//! looking the files up one by one finds.

use super::*;
use crate::integrations::github::tests::{FakeGitHub, github_pool};

const KEY: [u8; 32] = [7; 32];
const PIPELINE: &str = "version: 1\nplatforms: [android]\n";
/// Listed, but deleted before it is read.
const GONE: &str = ".oore/gone.yaml";
const LINK: &str = ".oore/link.yaml";
const FILES: &[&str] = &[
    ".oore.release.yaml",
    ".oore.yaml",
    ".oore/adhoc/one.yaml",
    ".oore/adhoc/too/deep.yaml",
    ".oore/b/two.yml",
    ".oore/c/x.yaml",
    ".oore/ci.yaml",
    ".oore/d/x.yaml",
    ".oore/e/x.yaml",
    ".oore/f/notes.md",
    GONE,
    ".oore/g/x.yaml",
    ".oore/h/x.yaml",
    ".oore/i/ninth-directory.yaml",
    LINK,
    "android/app/build.gradle.kts",
    "ios/Podfile",
    "lib/macos/Podfile",
    "pubspec.yaml",
];

/// `(path, is a directory)` below `directory`, which ends in `/` or is empty.
fn entries(directory: &str) -> Vec<(String, bool)> {
    let mut found = Vec::new();
    for file in FILES {
        let Some(rest) = file.strip_prefix(directory) else {
            continue;
        };
        let entry = match rest.split_once('/') {
            Some((name, _)) => (name.to_string(), true),
            None => (rest.to_string(), false),
        };
        if !found.contains(&entry) {
            found.push(entry);
        }
    }
    found
}

fn tree(truncated: bool) -> String {
    let mut tree = Vec::new();
    let mut directories = vec![String::new()];
    while let Some(directory) = directories.pop() {
        for (name, is_directory) in entries(&directory) {
            let path = format!("{directory}{name}");
            if is_directory {
                directories.push(format!("{path}/"));
            }
            tree.push(serde_json::json!({
                "path": path,
                "sha": "aa",
                "type": if is_directory { "tree" } else { "blob" },
                "mode": if is_directory { "040000" } else if path == LINK { "120000" } else { "100644" },
            }));
        }
    }
    if truncated {
        tree.truncate(3);
    }
    serde_json::json!({ "tree": tree, "truncated": truncated }).to_string()
}

/// The branch says how the repository answers.
fn repository(call: &str, _token: &str) -> (u16, String) {
    let (path, query) = call.split_once('?').unwrap();
    let path = path.strip_prefix("/repos/acme/app/").unwrap();
    if let Some(branch) = path.strip_prefix("git/trees/") {
        return match branch {
            "missing" => (404, String::new()),
            "broken" => (500, String::new()),
            "limited" => (403, "API rate limit exceeded".into()),
            _ => (200, tree(branch == "cut")),
        };
    }
    let path = path
        .strip_prefix("contents")
        .unwrap()
        .trim_start_matches('/');
    if FILES.contains(&path) {
        return match path {
            GONE => (404, String::new()),
            "pubspec.yaml" => (200, "name: coin\nflutter:\n".into()),
            ".oore/ci.yaml" if query == "ref=one-fails" => (502, String::new()),
            ".oore/d/x.yaml" if query == "ref=one-fails" => (500, String::new()),
            ".oore/c/x.yaml" => (200, "version: 1\nnope: [".into()),
            _ => (200, PIPELINE.into()),
        };
    }
    let directory = if path.is_empty() {
        String::new()
    } else {
        format!("{path}/")
    };
    let entries = entries(&directory);
    if entries.is_empty() {
        return (404, String::new());
    }
    let listed = entries
        .into_iter()
        .map(|(name, is_directory)| {
            let kind = match (is_directory, format!("{directory}{name}") == LINK) {
                (true, _) => "dir",
                (_, true) => "symlink",
                _ => "file",
            };
            serde_json::json!({ "name": name, "type": kind })
        })
        .collect::<Vec<_>>();
    (200, serde_json::json!(listed).to_string())
}

fn source(integration_id: String) -> ProjectSource {
    ProjectSource {
        repository_id: "r1".into(),
        provider: ScmProvider::Github,
        integration_id,
        installation_external_id: "9".into(),
        repository_external_id: "7".into(),
        full_name: "acme/app".into(),
        host_url: "https://github.com".into(),
        auth_mode: "github_app".into(),
        local_path: None,
        default_reference: Some("main".into()),
    }
}

async fn detect(
    pool: &sqlx::SqlitePool,
    source: &ProjectSource,
    branch: &str,
) -> Result<serde_json::Value, String> {
    let ((pubspec, platforms), workflows) = detect_github_app(pool, &KEY, source, branch)
        .await
        .map_err(|(_, body)| body.0.error)?;
    let workflows = workflows.map_err(|(_, body)| body.0.error);
    Ok(serde_json::json!([pubspec, platforms, workflows]))
}

#[tokio::test]
async fn one_file_list_gives_the_same_answer_as_single_reads() {
    let github = FakeGitHub::start(repository).await;
    let (pool, integration) = github_pool().await;
    let source = source(integration);

    let from_list = detect(&pool, &source, "main").await.unwrap();
    let calls = github.take_calls();
    assert!(calls[0].contains("/git/trees/main?"), "{calls:?}");
    // One read each: pubspec, and the config files that are listed.
    assert_eq!(calls.len(), 1 + 1 + 11, "{calls:?}");
    assert_eq!(github.minted(), 1);

    assert_eq!(from_list[0], "name: coin\nflutter:\n");
    assert_eq!(from_list[1], serde_json::json!(["android", "ios"]));
    let paths = from_list[2]["Ok"][0]
        .as_array()
        .unwrap()
        .iter()
        .map(|workflow| workflow["path"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            ".oore.yaml",
            ".oore.release.yaml",
            ".oore/ci.yaml",
            ".oore/adhoc/one.yaml",
            ".oore/b/two.yml",
            ".oore/c/x.yaml",
            ".oore/d/x.yaml",
            ".oore/e/x.yaml",
            ".oore/g/x.yaml",
            ".oore/h/x.yaml",
        ]
    );

    for branch in ["cut", "missing", "broken"] {
        assert_eq!(detect(&pool, &source, branch).await.unwrap(), from_list);
        let calls = github.take_calls();
        assert!(calls.iter().any(|call| call.contains("/contents/.oore?")));
        assert_eq!(
            calls.iter().filter(|call| call.contains("/trees/")).count(),
            1
        );
    }
}

#[tokio::test]
async fn the_first_file_that_fails_gives_the_error() {
    let github = FakeGitHub::start(repository).await;
    let (pool, integration) = github_pool().await;
    let source = source(integration);
    let (_, body) = discover_at(&pool, &KEY, &source, "one-fails", None)
        .await
        .err()
        .unwrap();
    assert!(body.0.error.contains("GitHub returned 502"), "{body:?}");

    // Giving up on a read can close its connection, and with it a database in
    // memory, so each step starts with a new one.
    let (pool, integration) = github_pool().await;
    let source = self::source(integration);
    // Detection still names the app and its platforms.
    let detected = detect(&pool, &source, "one-fails").await.unwrap();
    assert_eq!(detected[1], serde_json::json!(["android", "ios"]));
    assert!(detected[2]["Err"].is_string());

    let (pool, integration) = github_pool().await;
    let source = self::source(integration);
    let limited = detect(&pool, &source, "limited").await.unwrap_err();
    assert!(limited.contains("GitHub returned 403"), "{limited}");
    // Reads given up on above may still arrive, so count this branch's only.
    let calls = github.take_calls();
    assert_eq!(calls.iter().filter(|c| c.contains("limited")).count(), 1);
}

#[tokio::test]
async fn an_asked_for_path_is_read_even_when_it_is_not_listed() {
    let github = FakeGitHub::start(repository).await;
    let (pool, integration) = github_pool().await;
    let source = source(integration);
    let asked = Some("ci/other.yaml");
    let (workflows, truncated) = discover_at(&pool, &KEY, &source, "main", asked)
        .await
        .unwrap();
    // The repository has one folder more than Oore looks in.
    assert!(truncated);
    assert_eq!(workflows[0].path, ".oore.yaml");
    let calls = github.take_calls();
    assert!(calls.iter().any(|call| call.contains("ci/other.yaml")));
}
