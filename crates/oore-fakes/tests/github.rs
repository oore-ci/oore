//! The GitHub stand-in, driven over HTTP as GitHub's documents describe.

#![cfg(feature = "github")]

use std::time::Duration;

use jsonwebtoken::{Algorithm, EncodingKey, Header};
use oore_fakes::github::{App, Commit, GitHub, PullRequest, Repos};
use reqwest::{Client, Response, StatusCode};
use serde_json::{Value, json};

const PERMISSIONS: &[(&str, &str)] = &[
    ("contents", "read"),
    ("checks", "write"),
    ("pull_requests", "write"),
    ("statuses", "write"),
];
const EVENTS: &[&str] = &["push", "pull_request"];

/// An app installed on `acme`, which has the private repository `acme/app`
/// with one commit on `main`.
struct World {
    github: GitHub,
    app: App,
    installation: u64,
    http: Client,
    first: String,
}

impl World {
    async fn start() -> Self {
        let github = GitHub::start().await;
        let app = github.create_app(
            "Oore CI",
            "octocat",
            PERMISSIONS,
            EVENTS,
            Some("https://ci.example.com/v1/webhooks/github"),
        );
        github.create_repo("acme/app", true);
        let first = github
            .push(
                "acme/app",
                "main",
                Commit::new("Start").write("README.md", "# App\n"),
            )
            .sha;
        let installation = github.install(app.id, "acme", Repos::All).id;
        Self {
            github,
            app,
            installation,
            http: Client::builder()
                .user_agent("stand-in-tests")
                .build()
                .unwrap(),
            first,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.github.served.url)
    }

    fn now(&self) -> i64 {
        self.github.served.shared.clock.now()
    }

    /// Whether the stand-in read `time` off its clock at some moment since
    /// `asked`, which the test read before it asked. The clock ticks, so a
    /// test cannot compare with a second reading of its own.
    fn told_the_time(&self, asked: i64, time: i64) -> bool {
        (asked..=self.now()).contains(&time)
    }

    /// A JWT for the app, issued `issued` and expiring `expires` seconds
    /// from now.
    fn jwt(&self, issued: i64, expires: i64) -> String {
        sign(&self.app, self.now() + issued, self.now() + expires)
    }

    async fn as_app(&self, method: &str, path: &str, jwt: &str) -> Response {
        self.http
            .request(method.parse().unwrap(), self.url(path))
            .bearer_auth(jwt)
            .send()
            .await
            .unwrap()
    }

    /// A new access token for the whole installation.
    async fn token(&self) -> String {
        self.narrow_token(json!({})).await
    }

    async fn narrow_token(&self, body: Value) -> String {
        let path = format!("/app/installations/{}/access_tokens", self.installation);
        let response = self
            .http
            .post(self.url(&path))
            .bearer_auth(self.jwt(-60, 540))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
        json_of(response).await["token"]
            .as_str()
            .unwrap()
            .to_string()
    }

    async fn get(&self, token: &str, path: &str) -> Response {
        self.http
            .get(self.url(path))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
    }

    async fn send(&self, token: &str, method: &str, path: &str, body: Value) -> Response {
        self.http
            .request(method.parse().unwrap(), self.url(path))
            .bearer_auth(token)
            .header("X-GitHub-Api-Version", "2022-11-28")
            .json(&body)
            .send()
            .await
            .unwrap()
    }
}

fn sign(app: &App, issued_at: i64, expires_at: i64) -> String {
    jsonwebtoken::encode(
        &Header::new(Algorithm::RS256),
        &json!({ "iat": issued_at, "exp": expires_at, "iss": app.client_id }),
        &EncodingKey::from_rsa_pem(app.private_key.as_bytes()).unwrap(),
    )
    .unwrap()
}

async fn json_of(response: Response) -> Value {
    response.json().await.unwrap()
}

/// The answer's status and its JSON body.
async fn answer(response: Response) -> (StatusCode, Value) {
    (response.status(), json_of(response).await)
}

fn header<'a>(response: &'a Response, name: &str) -> &'a str {
    response.headers()[name].to_str().unwrap()
}

#[tokio::test]
async fn an_app_proves_itself_with_a_jwt_of_at_most_ten_minutes() {
    let world = World::start().await;

    let app = world.as_app("GET", "/app", &world.jwt(-60, 600)).await;
    assert_eq!(app.status(), 200);
    assert_eq!(json_of(app).await["slug"], "oore-ci");

    let (status, body) = answer(world.as_app("GET", "/app", &world.jwt(-60, 660)).await).await;
    assert_eq!(status, 401);
    assert_eq!(
        body["message"],
        "'Expiration time' claim ('exp') is too far in the future"
    );
    assert_eq!(body["status"], "401");
    assert!(body["documentation_url"].is_string());

    for (issued, expires) in [(-700, -100), (30, 300)] {
        let refused = world
            .as_app("GET", "/app", &world.jwt(issued, expires))
            .await;
        assert_eq!(refused.status(), 401, "iat {issued}, exp {expires}");
    }

    // A token that was good expires by GitHub's clock.
    let jwt = world.jwt(-60, 540);
    world
        .github
        .served
        .shared
        .clock
        .advance(Duration::from_secs(541));
    let asked = world.now();
    let late = world.as_app("GET", "/app", &jwt).await;
    assert_eq!(late.status(), 401);
    // The `Date` header tells GitHub's time, for a caller whose clock is off.
    let date = chrono::DateTime::parse_from_rfc2822(header(&late, "date")).unwrap();
    assert!(world.told_the_time(asked, date.timestamp()), "{date}");

    // An installation on an enterprise has an account without a login.
    world.github.enterprise("acme-corp");
    world.github.install(world.app.id, "acme-corp", Repos::All);
    let installations = world
        .as_app("GET", "/app/installations", &world.jwt(-60, 540))
        .await;
    let installations = json_of(installations).await;
    assert_eq!(installations[0]["account"]["login"], "acme");
    assert_eq!(installations[0]["target_type"], "Organization");
    assert_eq!(installations[1]["account"]["slug"], "acme-corp");
    assert_eq!(installations[1]["account"]["login"], Value::Null);
    assert_eq!(installations[1]["target_type"], "Enterprise");

    // Signed by a key GitHub no longer has.
    world.github.delete_app_key(world.app.id);
    let refused = world.as_app("GET", "/app", &world.jwt(-60, 540)).await;
    assert_eq!(refused.status(), 401);
}

#[tokio::test]
async fn a_manifest_code_registers_the_app_once_within_an_hour() {
    let github = GitHub::start().await;
    let http = Client::builder()
        .user_agent("stand-in-tests")
        .build()
        .unwrap();
    let manifest = json!({
        "name": "Oore CI (acme)",
        "url": "https://ci.example.com",
        "hook_attributes": { "url": "https://ci.example.com/v1/webhooks/github" },
        "default_permissions": { "contents": "read", "checks": "write" },
        "default_events": ["push"],
    });
    github.prepare_manifest_code("code-1", manifest.clone(), "octocat");
    github.prepare_manifest_code("code-late", manifest, "octocat");
    let convert = |code: &'static str| {
        http.post(format!(
            "{}/app-manifests/{code}/conversions",
            github.served.url
        ))
        .send()
    };

    let (status, app) = answer(convert("code-1").await.unwrap()).await;
    assert_eq!(status, 201);
    assert_eq!(app["slug"], "oore-ci--acme");
    assert_eq!(app["owner"]["login"], "octocat");
    assert_eq!(app["permissions"]["checks"], "write");
    assert!(app["client_secret"].is_string() && app["webhook_secret"].is_string());
    // The key is the PKCS#1 file GitHub hands out, and it signs for the app.
    let pem = app["pem"].as_str().unwrap();
    assert!(pem.starts_with("-----BEGIN RSA PRIVATE KEY-----"));
    let registered = github.app("oore-ci--acme").unwrap();
    assert_eq!(registered.private_key, pem);
    let now = github.served.shared.clock.now();
    let seen = http
        .get(format!("{}/app", github.served.url))
        .bearer_auth(sign(&registered, now - 60, now + 540))
        .send()
        .await
        .unwrap();
    assert_eq!(json_of(seen).await["id"], app["id"]);

    assert_eq!(convert("code-1").await.unwrap().status(), 404);
    github
        .served
        .shared
        .clock
        .advance(Duration::from_secs(3601));
    assert_eq!(convert("code-late").await.unwrap().status(), 404);
    assert_eq!(convert("never-issued").await.unwrap().status(), 404);
}

#[tokio::test]
async fn an_installation_token_lives_one_hour_and_dies_with_the_installation() {
    let world = World::start().await;
    let path = format!("/app/installations/{}/access_tokens", world.installation);
    let asked = world.now();
    let created = world.as_app("POST", &path, &world.jwt(-60, 540)).await;
    assert_eq!(created.status(), 201);
    let created = json_of(created).await;
    let expires_at = chrono::DateTime::parse_from_rfc3339(created["expires_at"].as_str().unwrap());
    let expires_at = expires_at.unwrap().timestamp();
    assert!(
        world.told_the_time(asked, expires_at - 3600),
        "{expires_at}"
    );
    assert_eq!(created["permissions"]["checks"], "write");
    let token = created["token"].as_str().unwrap();

    // Both spellings of the header carry a token.
    let listed = world
        .http
        .get(world.url("/installation/repositories"))
        .header("Authorization", format!("token {token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        json_of(listed).await["repositories"][0]["full_name"],
        "acme/app"
    );

    world.github.suspend(world.installation);
    let (status, body) = answer(world.get(token, "/installation/repositories").await).await;
    assert_eq!(
        (status.as_u16(), &body["message"]),
        (403, &json!("This installation has been suspended"))
    );
    assert_eq!(
        world
            .as_app("POST", &path, &world.jwt(-60, 540))
            .await
            .status(),
        403
    );
    let installations = world
        .as_app("GET", "/app/installations", &world.jwt(-60, 540))
        .await;
    assert!(json_of(installations).await[0]["suspended_at"].is_string());

    world.github.unsuspend(world.installation);
    assert_eq!(
        world
            .get(token, "/installation/repositories")
            .await
            .status(),
        200
    );

    world
        .github
        .served
        .shared
        .clock
        .advance(Duration::from_secs(3600));
    let (status, body) = answer(world.get(token, "/installation/repositories").await).await;
    assert_eq!(
        (status.as_u16(), &body["message"]),
        (401, &json!("Bad credentials"))
    );

    let fresh = world.token().await;
    world.github.uninstall(world.installation);
    assert_eq!(
        world
            .get(&fresh, "/installation/repositories")
            .await
            .status(),
        401
    );
    assert_eq!(
        world
            .as_app("POST", &path, &world.jwt(-60, 540))
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn a_token_reaches_only_what_the_installation_and_its_narrowing_allow() {
    let world = World::start().await;
    world.github.create_repo("acme/site", true);
    world.github.push(
        "acme/site",
        "main",
        Commit::new("Start").write("index.html", "hi"),
    );
    world.github.create_repo("other/secret", true);
    world
        .github
        .push("other/secret", "main", Commit::new("Start").write("a", "b"));
    world.github.create_repo("other/open", false);
    world
        .github
        .push("other/open", "main", Commit::new("Start").write("a", "b"));

    let token = world.token().await;
    assert_eq!(
        world
            .get(&token, "/repos/acme/site/contents/index.html")
            .await
            .status(),
        200
    );
    // A private repository of another account does not exist for this app.
    let (status, body) = answer(world.get(&token, "/repos/other/secret").await).await;
    assert_eq!(
        (status.as_u16(), &body["message"]),
        (404, &json!("Not Found"))
    );
    // A public one can be read, and not written to.
    assert_eq!(
        world
            .get(&token, "/repos/other/open/commits/main")
            .await
            .status(),
        200
    );

    let narrow = world
        .narrow_token(json!({ "repositories": ["app"], "permissions": { "contents": "read" } }))
        .await;
    assert_eq!(
        world
            .get(&narrow, "/repos/acme/app/commits/main")
            .await
            .status(),
        200
    );
    assert_eq!(
        world
            .get(&narrow, "/repos/acme/site/commits/main")
            .await
            .status(),
        404
    );
    let listed = json_of(world.get(&narrow, "/installation/repositories").await).await;
    assert_eq!(listed["total_count"], 1);
    let run = json!({ "name": "build", "head_sha": world.first });
    let (status, body) = answer(
        world
            .send(&narrow, "POST", "/repos/acme/app/check-runs", run.clone())
            .await,
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(body["message"], "Resource not accessible by integration");

    // More than the installation has cannot be asked for.
    let path = format!("/app/installations/{}/access_tokens", world.installation);
    for body in [
        json!({ "repositories": ["secret"] }),
        json!({ "permissions": { "contents": "write" } }),
    ] {
        let refused = world
            .http
            .post(world.url(&path))
            .bearer_auth(world.jwt(-60, 540))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), 422, "{body}");
    }

    // The account's owner takes the checks permission away.
    world
        .github
        .set_installation_permissions(world.installation, &[("contents", "read")]);
    let weaker = world.token().await;
    let refused = world
        .send(&weaker, "POST", "/repos/acme/app/check-runs", run)
        .await;
    assert_eq!(refused.status(), 403);
}

#[tokio::test]
async fn lists_come_in_pages_of_at_most_a_hundred_with_link_headers() {
    let world = World::start().await;
    for number in 0..120 {
        world
            .github
            .create_repo(&format!("acme/extra-{number}"), true);
    }
    let token = world.token().await;

    let first = world
        .get(&token, "/installation/repositories?per_page=500")
        .await;
    let link = header(&first, "link").to_string();
    let base = &world.github.served.url;
    assert_eq!(
        link,
        format!(
            "<{base}/installation/repositories?per_page=500&page=2>; rel=\"next\", \
             <{base}/installation/repositories?per_page=500&page=2>; rel=\"last\""
        )
    );
    let first = json_of(first).await;
    assert_eq!(first["total_count"], 121);
    assert_eq!(first["repositories"].as_array().unwrap().len(), 100);

    let second = world
        .get(&token, "/installation/repositories?per_page=100&page=2")
        .await;
    assert!(header(&second, "link").contains("rel=\"prev\""));
    assert!(!header(&second, "link").contains("rel=\"next\""));
    assert_eq!(
        json_of(second).await["repositories"]
            .as_array()
            .unwrap()
            .len(),
        21
    );

    let default = json_of(world.get(&token, "/installation/repositories").await).await;
    assert_eq!(default["repositories"].as_array().unwrap().len(), 30);
}

#[tokio::test]
async fn requests_need_a_user_agent_and_a_version_github_knows() {
    let world = World::start().await;
    let token = world.token().await;
    let bare = Client::new();

    let no_agent = bare
        .get(world.url("/repos/acme/app"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(no_agent.status(), 403);
    assert!(no_agent.text().await.unwrap().contains("User-Agent"));

    for (version, status) in [
        ("2022-11-28", 200),
        ("2026-03-10", 200),
        ("2019-01-01", 400),
    ] {
        let response = world
            .http
            .get(world.url("/repos/acme/app"))
            .bearer_auth(&token)
            .header("X-GitHub-Api-Version", version)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{version}");
    }

    let (status, body) = answer(world.get("not-a-token", "/repos/acme/app").await).await;
    assert_eq!(
        (status.as_u16(), &body["message"]),
        (401, &json!("Bad credentials"))
    );
    // Without credentials a private repository is not there.
    let anonymous = world
        .http
        .get(world.url("/repos/acme/app"))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 404);
    assert_eq!(header(&anonymous, "x-ratelimit-limit"), "60");
}

#[tokio::test]
async fn the_primary_rate_limit_refuses_until_its_reset() {
    let world = World::start().await;
    let token = world.token().await;

    let asked = world.now();
    let counted = world.get(&token, "/repos/acme/app").await;
    assert_eq!(header(&counted, "x-ratelimit-limit"), "5000");
    assert_eq!(header(&counted, "x-ratelimit-remaining"), "4999");
    assert_eq!(header(&counted, "x-ratelimit-used"), "1");
    assert_eq!(header(&counted, "x-ratelimit-resource"), "core");
    let reset: i64 = header(&counted, "x-ratelimit-reset").parse().unwrap();
    assert!(world.told_the_time(asked, reset - 3600), "{reset}");

    // An unchanged answer is a 304 and costs nothing.
    let etag = header(&counted, "etag").to_string();
    let unchanged = world
        .http
        .get(world.url("/repos/acme/app"))
        .bearer_auth(&token)
        .header("If-None-Match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(unchanged.status(), 304);
    assert_eq!(header(&unchanged, "x-ratelimit-used"), "1");

    let asked = world.now();
    world
        .github
        .exhaust_rate_limit(world.installation, Duration::from_secs(120));
    let limited = world.get(&token, "/repos/acme/app").await;
    assert_eq!(limited.status(), 403);
    assert_eq!(header(&limited, "x-ratelimit-remaining"), "0");
    let reset: i64 = header(&limited, "x-ratelimit-reset").parse().unwrap();
    assert!(world.told_the_time(asked, reset - 120), "{reset}");
    assert!(limited.headers().get("retry-after").is_none());
    let body = json_of(limited).await;
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .starts_with("API rate limit exceeded")
    );

    world.github.answer_rate_limits_with_429(true);
    assert_eq!(world.get(&token, "/repos/acme/app").await.status(), 429);

    world
        .github
        .served
        .shared
        .clock
        .advance(Duration::from_secs(120));
    let again = world.get(&token, "/repos/acme/app").await;
    assert_eq!(again.status(), 200);
    assert_eq!(header(&again, "x-ratelimit-remaining"), "4999");
}

#[tokio::test]
async fn the_secondary_rate_limit_names_its_wait() {
    let world = World::start().await;
    let token = world.token().await;

    world
        .github
        .trip_secondary_limit(Some(Duration::from_secs(60)));
    let limited = world.get(&token, "/repos/acme/app").await;
    assert_eq!(limited.status(), 403);
    assert_eq!(header(&limited, "retry-after"), "60");
    assert_ne!(header(&limited, "x-ratelimit-remaining"), "0");
    let body = json_of(limited).await;
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("secondary rate limit")
    );

    world
        .github
        .served
        .shared
        .clock
        .advance(Duration::from_secs(60));
    assert_eq!(world.get(&token, "/repos/acme/app").await.status(), 200);

    // GitHub does not always say how long to wait.
    world.github.trip_secondary_limit(None);
    let limited = world.get(&token, "/repos/acme/app").await;
    assert_eq!(limited.status(), 403);
    assert!(limited.headers().get("retry-after").is_none());
    world.github.clear_secondary_limit();
    assert_eq!(world.get(&token, "/repos/acme/app").await.status(), 200);
}

#[tokio::test]
async fn commits_are_found_by_branch_tag_and_sha_and_compared_from_where_they_parted() {
    let world = World::start().await;
    let github = &world.github;
    github.push(
        "acme/app",
        "main",
        Commit::new("Add lib\n\nWith a body.").write("lib/a.dart", "a\n"),
    );
    let feature = github.push_commits(
        "acme/app",
        "feature/login",
        vec![
            Commit::new("Move a")
                .remove("lib/a.dart")
                .write("lib/b.dart", "a\n")
                .login("mona"),
            Commit::new("Describe").write("README.md", "# App\nmore\n"),
        ],
    );
    let main = github
        .push(
            "acme/app",
            "main",
            Commit::new("On main").write("main.txt", "x"),
        )
        .sha;
    github.push_tag("acme/app", "v1", &main);
    let token = world.token().await;

    for reference in ["main", "heads/main", "v1", "tags/v1", &main, &main[..8]] {
        let found = world
            .get(&token, &format!("/repos/acme/app/commits/{reference}"))
            .await;
        assert_eq!(json_of(found).await["sha"], main.as_str(), "{reference}");
    }
    let by_branch = world
        .get(&token, "/repos/acme/app/commits/feature%2Flogin")
        .await;
    let by_branch = json_of(by_branch).await;
    assert_eq!(by_branch["commit"]["message"], "Describe");
    assert_eq!(by_branch["author"], Value::Null);
    assert_eq!(by_branch["files"][0]["filename"], "README.md");
    assert_eq!(by_branch["files"][0]["status"], "modified");

    let (status, body) = answer(world.get(&token, "/repos/acme/app/commits/nowhere").await).await;
    assert_eq!(status, 422);
    assert_eq!(body["message"], "No commit found for SHA: nowhere");

    let compared = world
        .get(&token, "/repos/acme/app/compare/main...feature%2Flogin")
        .await;
    let compared = json_of(compared).await;
    assert_eq!(compared["status"], "diverged");
    assert_eq!(
        (&compared["ahead_by"], &compared["behind_by"]),
        (&json!(2), &json!(1))
    );
    let titles: Vec<&str> = compared["commits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|commit| commit["commit"]["message"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Move a", "Describe"]);
    assert_eq!(compared["commits"][0]["author"]["login"], "mona");
    // Files since the two parted: what only `main` changed is not among them.
    let files: Vec<(&str, &str, Option<&str>)> = compared["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| {
            (
                file["filename"].as_str().unwrap(),
                file["status"].as_str().unwrap(),
                file["previous_filename"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        files,
        [
            ("README.md", "modified", None),
            ("lib/b.dart", "renamed", Some("lib/a.dart")),
        ]
    );

    // In pages, the files come with the first page only.
    let paged = world
        .get(
            &token,
            "/repos/acme/app/compare/main...feature%2Flogin?per_page=1&page=2",
        )
        .await;
    let paged = json_of(paged).await;
    assert_eq!(paged["commits"].as_array().unwrap().len(), 1);
    assert_eq!(paged["commits"][0]["sha"], feature.sha.as_str());
    assert_eq!(paged["files"], json!([]));
    assert_eq!(paged["total_commits"], 2);

    for unknown in ["main...nowhere", "main..feature%2Flogin"] {
        let missing = world
            .get(&token, &format!("/repos/acme/app/compare/{unknown}"))
            .await;
        assert_eq!(missing.status(), 404, "{unknown}");
    }
}

#[tokio::test]
async fn contents_are_base64_json_raw_bytes_or_a_directory_listing() {
    let world = World::start().await;
    let big = vec![b'x'; 1024 * 1024 + 1];
    world.github.push(
        "acme/app",
        "release",
        Commit::new("Config")
            .write(".oore/android.yaml", "name: android\n")
            .write(".oore/ios/release.yaml", "name: ios\n")
            .symlink("current.yaml", ".oore/android.yaml")
            .symlink("dangling", "nowhere")
            .write("big.bin", &big),
    );
    let token = world.token().await;
    let raw = |path: &'static str| {
        world
            .http
            .get(world.url(path))
            .bearer_auth(&token)
            .header("Accept", "application/vnd.github.raw+json")
            .send()
    };

    let file = world
        .get(
            &token,
            "/repos/acme/app/contents/.oore/android.yaml?ref=release",
        )
        .await;
    let file = json_of(file).await;
    assert_eq!(
        (&file["type"], &file["encoding"]),
        (&json!("file"), &json!("base64"))
    );
    assert_eq!(file["content"], "bmFtZTogYW5kcm9pZAo=\n");
    assert_eq!(file["size"], 14);
    // `git hash-object` gives the same name.
    assert_eq!(file["sha"], "2eb5271366fec516ed72f2a209cedfa7bac213ca");

    let bytes = raw("/repos/acme/app/contents/.oore/android.yaml?ref=release")
        .await
        .unwrap();
    assert_eq!(bytes.text().await.unwrap(), "name: android\n");
    // A link to a file in the repository gives that file.
    let linked = raw("/repos/acme/app/contents/current.yaml?ref=release")
        .await
        .unwrap();
    assert_eq!(linked.text().await.unwrap(), "name: android\n");
    let dangling = world
        .get(&token, "/repos/acme/app/contents/dangling?ref=release")
        .await;
    let dangling = json_of(dangling).await;
    assert_eq!(
        (&dangling["type"], &dangling["target"]),
        (&json!("symlink"), &json!("nowhere"))
    );

    let listing = world
        .get(&token, "/repos/acme/app/contents/.oore?ref=release")
        .await;
    let listing = json_of(listing).await;
    let entries: Vec<(&str, &str)> = listing
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().unwrap(),
                entry["type"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(entries, [("android.yaml", "file"), ("ios", "dir")]);
    let root = json_of(
        world
            .get(&token, "/repos/acme/app/contents/?ref=release")
            .await,
    )
    .await;
    assert_eq!(root.as_array().unwrap().len(), 5);

    // The default branch does not have the file; nor does any branch `gone`.
    for path in [
        "/repos/acme/app/contents/.oore/android.yaml",
        "/repos/acme/app/contents/README.md?ref=gone",
    ] {
        let (status, body) = answer(world.get(&token, path).await).await;
        assert_eq!(status, 404, "{path}");
        assert!(body["message"].is_string());
    }

    // Over 1 MB a file is given raw, and not as base64.
    let (status, body) = answer(
        world
            .get(&token, "/repos/acme/app/contents/big.bin?ref=release")
            .await,
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(body["errors"][0]["code"], "too_large");
    let bytes = raw("/repos/acme/app/contents/big.bin?ref=release")
        .await
        .unwrap();
    assert_eq!(bytes.bytes().await.unwrap().len(), big.len());
}

#[tokio::test]
async fn a_tree_lists_one_level_or_all_of_them_and_says_when_it_is_cut_short() {
    let world = World::start().await;
    let pushed = world.github.push(
        "acme/app",
        "main",
        Commit::new("Config")
            .write(".oore/ios/release.yaml", "name: ios\n")
            .symlink("link", "README.md"),
    );
    let token = world.token().await;
    let paths = |tree: &Value| -> Vec<(String, String, String)> {
        tree["tree"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| {
                let text = |field: &str| entry[field].as_str().unwrap().to_string();
                (text("path"), text("type"), text("mode"))
            })
            .collect()
    };
    let entry =
        |path: &str, kind: &str, mode: &str| (path.to_string(), kind.to_string(), mode.to_string());

    let top = json_of(world.get(&token, "/repos/acme/app/git/trees/main").await).await;
    assert_eq!(
        paths(&top),
        [
            entry(".oore", "tree", "040000"),
            entry("README.md", "blob", "100644"),
            entry("link", "blob", "120000"),
        ]
    );
    assert_eq!(top["truncated"], false);

    let path = format!("/repos/acme/app/git/trees/{}?recursive=1", pushed.sha);
    let all = json_of(world.get(&token, &path).await).await;
    assert_eq!(all["sha"], top["sha"]);
    assert_eq!(
        paths(&all),
        [
            entry(".oore", "tree", "040000"),
            entry(".oore/ios", "tree", "040000"),
            entry(".oore/ios/release.yaml", "blob", "100644"),
            entry("README.md", "blob", "100644"),
            entry("link", "blob", "120000"),
        ]
    );
    // A tree's own name finds it too, with paths from there.
    let below = format!(
        "/repos/acme/app/git/trees/{}?recursive=true",
        all["tree"][0]["sha"].as_str().unwrap()
    );
    let below = json_of(world.get(&token, &below).await).await;
    assert_eq!(paths(&below)[1].0, "ios/release.yaml");

    world.github.truncate_trees_over(2);
    let cut = json_of(world.get(&token, &path).await).await;
    assert_eq!(cut["truncated"], true);
    assert_eq!(cut["tree"].as_array().unwrap().len(), 2);

    assert_eq!(
        world
            .get(&token, "/repos/acme/app/git/trees/nowhere")
            .await
            .status(),
        404
    );
}

#[tokio::test]
async fn a_check_run_follows_a_build_and_github_holds_it_to_the_rules() {
    let world = World::start().await;
    let token = world.token().await;
    let sha = &world.first;
    let runs = "/repos/acme/app/check-runs";

    let created = world
        .send(
            &token,
            "POST",
            runs,
            json!({
                "name": "Oore / android",
                "head_sha": sha,
                "external_id": "build-1",
                "status": "queued",
                "output": { "title": "Queued", "summary": "Waiting for a runner." },
            }),
        )
        .await;
    assert_eq!(created.status(), 201);
    let created = json_of(created).await;
    assert_eq!(
        (&created["status"], &created["conclusion"]),
        (&json!("queued"), &Value::Null)
    );
    assert_eq!(created["app"]["slug"], "oore-ci");
    let id = created["id"].as_u64().unwrap();

    let done = world
        .send(
            &token,
            "PATCH",
            &format!("{runs}/{id}"),
            json!({
                "conclusion": "failure",
                "completed_at": "2026-12-29T10:00:00Z",
                "output": { "title": "Failed", "summary": "Tests failed." },
            }),
        )
        .await;
    assert_eq!(done.status(), 200);
    let done = json_of(done).await;
    // A conclusion completes the run.
    assert_eq!(done["status"], "completed");
    assert_eq!(done["completed_at"], "2026-12-29T10:00:00Z");
    assert_eq!(
        world.github.check_runs("acme/app", sha)[0]["output"]["title"],
        "Failed"
    );

    // A second build of the same commit makes a second run of the name.
    let second = world
        .send(
            &token,
            "POST",
            runs,
            json!({ "name": "Oore / android", "head_sha": sha, "external_id": "build-2" }),
        )
        .await;
    let second = json_of(second).await["id"].as_u64().unwrap();
    world
        .send(
            &token,
            "POST",
            runs,
            json!({ "name": "Oore / ios", "head_sha": sha }),
        )
        .await;
    let ids = |listed: Value| -> Vec<u64> {
        listed["check_runs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|run| run["id"].as_u64().unwrap())
            .collect()
    };
    let named = format!("/repos/acme/app/commits/{sha}/check-runs?check_name=Oore%20%2F%20android");
    let all = json_of(world.get(&token, &format!("{named}&filter=all")).await).await;
    assert_eq!(all["total_count"], 2);
    assert_eq!(ids(all), [id, second]);
    assert_eq!(
        ids(json_of(world.get(&token, &named).await).await),
        [second]
    );
    let on_branch = json_of(
        world
            .get(&token, "/repos/acme/app/commits/main/check-runs")
            .await,
    )
    .await;
    assert_eq!(on_branch["total_count"], 2);

    let long = "x".repeat(65536);
    let annotation = json!({
        "path": "a", "start_line": 1, "end_line": 1, "annotation_level": "warning", "message": "m",
    });
    for (body, field, code) in [
        (json!({ "head_sha": sha }), "name", "missing_field"),
        (
            json!({ "name": "n", "head_sha": sha, "status": "completed" }),
            "conclusion",
            "missing_field",
        ),
        (
            json!({ "name": "n", "head_sha": sha, "status": "waiting" }),
            "status",
            "invalid",
        ),
        (
            json!({ "name": "n", "head_sha": sha, "conclusion": "stale" }),
            "conclusion",
            "invalid",
        ),
        (
            json!({ "name": "n", "head_sha": sha, "output": { "summary": "s" } }),
            "output.title",
            "missing_field",
        ),
        (
            json!({ "name": "n", "head_sha": sha, "output": { "title": "t", "summary": long } }),
            "output.summary",
            "invalid",
        ),
        (
            json!({ "name": "n", "head_sha": sha, "output": { "title": "t", "summary": "s", "annotations": vec![annotation; 51] } }),
            "output.annotations",
            "invalid",
        ),
    ] {
        let (status, refused) = answer(world.send(&token, "POST", runs, body).await).await;
        assert_eq!(status, 422, "{field}");
        assert_eq!(refused["message"], "Validation Failed");
        assert_eq!(
            refused["errors"][0],
            json!({ "resource": "CheckRun", "field": field, "code": code })
        );
    }
    let unknown = json!({ "name": "n", "head_sha": "0123456789012345678901234567890123456789" });
    assert_eq!(
        world.send(&token, "POST", runs, unknown).await.status(),
        422
    );

    // A run GitHub no longer has cannot be updated.
    world.github.delete_check_run("acme/app", id);
    let gone = world
        .send(
            &token,
            "PATCH",
            &format!("{runs}/{id}"),
            json!({ "status": "in_progress" }),
        )
        .await;
    assert_eq!(gone.status(), 404);
}

#[tokio::test]
async fn an_app_comments_on_a_pull_request_and_edits_only_its_own_comment() {
    let world = World::start().await;
    let github = &world.github;
    github.push(
        "acme/app",
        "feature",
        Commit::new("Change").write("lib/a.dart", "a\n"),
    );
    let number = github
        .open_pull("acme/app", PullRequest::new("Add a", "feature", "main"))
        .number;
    let theirs = github.comment_as("acme/app", number, "mona", "Looks good");
    let token = world.token().await;
    let comments = format!("/repos/acme/app/issues/{number}/comments");

    let pull = json_of(
        world
            .get(&token, &format!("/repos/acme/app/pulls/{number}"))
            .await,
    )
    .await;
    assert_eq!(
        (&pull["head"]["ref"], &pull["base"]["ref"]),
        (&json!("feature"), &json!("main"))
    );
    assert_eq!(pull["base"]["sha"], world.first.as_str());
    assert_eq!(pull["changed_files"], 1);
    let files = json_of(
        world
            .get(&token, &format!("/repos/acme/app/pulls/{number}/files"))
            .await,
    )
    .await;
    assert_eq!(files[0]["filename"], "lib/a.dart");
    let open = json_of(world.get(&token, "/repos/acme/app/pulls?base=main").await).await;
    assert_eq!(open[0]["number"], number);

    let created = world
        .send(
            &token,
            "POST",
            &comments,
            json!({ "body": "<!-- oore -->\nBuild queued" }),
        )
        .await;
    assert_eq!(created.status(), 201);
    let created = json_of(created).await;
    assert_eq!(created["user"]["login"], "oore-ci[bot]");
    assert_eq!(created["user"]["type"], "Bot");
    let id = created["id"].as_u64().unwrap();

    github.served.shared.clock.advance(Duration::from_secs(600));
    let since = chrono::DateTime::from_timestamp(world.now() - 60, 0)
        .unwrap()
        .to_rfc3339();
    let updated = world
        .send(
            &token,
            "PATCH",
            &format!("/repos/acme/app/issues/comments/{id}"),
            json!({ "body": "<!-- oore -->\nBuild passed" }),
        )
        .await;
    assert_eq!(updated.status(), 200);
    assert_ne!(json_of(updated).await["updated_at"], created["updated_at"]);

    // Oldest first, and `since` leaves out what has not changed since.
    let all = json_of(world.get(&token, &comments).await).await;
    assert_eq!(all[0]["id"], theirs);
    assert_eq!(all[1]["body"], "<!-- oore -->\nBuild passed");
    let since = world
        .http
        .get(world.url(&comments))
        .query(&[("since", since)])
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    let since = json_of(since).await;
    assert_eq!(since.as_array().unwrap().len(), 1);
    assert_eq!(since[0]["id"], id);
    assert_eq!(github.comments("acme/app", number).len(), 2);

    let (status, body) = answer(world.send(&token, "POST", &comments, json!({})).await).await;
    assert_eq!(status, 422);
    assert_eq!(
        body["errors"][0],
        json!({ "resource": "IssueComment", "field": "body", "code": "missing_field" })
    );
    let blank = world
        .send(&token, "POST", &comments, json!({ "body": " " }))
        .await;
    assert_eq!(blank.status(), 422);
    let not_mine = world
        .send(
            &token,
            "PATCH",
            &format!("/repos/acme/app/issues/comments/{theirs}"),
            json!({ "body": "x" }),
        )
        .await;
    assert_eq!(not_mine.status(), 403);
    github.delete_comment("acme/app", id);
    let gone = world
        .send(
            &token,
            "PATCH",
            &format!("/repos/acme/app/issues/comments/{id}"),
            json!({ "body": "x" }),
        )
        .await;
    assert_eq!(gone.status(), 404);
    let no_pull = world
        .send(
            &token,
            "POST",
            "/repos/acme/app/issues/99/comments",
            json!({ "body": "x" }),
        )
        .await;
    assert_eq!(no_pull.status(), 404);
}

#[tokio::test]
async fn commit_statuses_combine_by_context_and_have_their_limits() {
    let world = World::start().await;
    let token = world.token().await;
    let path = format!("/repos/acme/app/statuses/{}", world.first);
    let post = |body: Value| world.send(&token, "POST", &path, body);

    let pending =
        post(json!({ "state": "pending", "context": "ci/oore", "description": "Queued" })).await;
    assert_eq!(pending.status(), 201);
    post(json!({ "state": "success", "context": "CI/Oore", "target_url": "https://ci.example.com/b/1" })).await;
    post(json!({ "state": "success", "context": "lint" })).await;

    let combined = world
        .get(&token, "/repos/acme/app/commits/main/status")
        .await;
    let combined = json_of(combined).await;
    // The later status of the same context, whatever its case, replaced the pending one.
    assert_eq!(
        (&combined["state"], &combined["total_count"]),
        (&json!("success"), &json!(2))
    );
    post(json!({ "state": "error", "context": "lint" })).await;
    let combined = json_of(
        world
            .get(&token, "/repos/acme/app/commits/main/status")
            .await,
    )
    .await;
    assert_eq!(combined["state"], "failure");
    let listed = world.github.statuses("acme/app", &world.first);
    assert_eq!(listed.len(), 4);
    assert_eq!(listed[0]["state"], "error");

    for (body, field) in [
        (json!({ "context": "x" }), "state"),
        (json!({ "state": "running" }), "state"),
        (
            json!({ "state": "success", "description": "d".repeat(141) }),
            "description",
        ),
    ] {
        let (status, refused) = answer(post(body).await).await;
        assert_eq!(status, 422, "{field}");
        assert_eq!(refused["message"], "Validation Failed");
        assert_eq!(refused["errors"][0]["resource"], "Status");
        assert_eq!(refused["errors"][0]["field"], field);
    }
    assert_eq!(
        post(json!({ "state": "success", "description": "d".repeat(140) }))
            .await
            .status(),
        201
    );

    // A thousand statuses of one context on one commit, and no more.
    for _ in 0..1000 {
        assert_eq!(
            post(json!({ "state": "pending", "context": "full" }))
                .await
                .status(),
            201
        );
    }
    let (status, refused) =
        answer(post(json!({ "state": "success", "context": "full" })).await).await;
    assert_eq!(status, 422);
    assert_eq!(refused["errors"][0]["field"], "context");
}

#[tokio::test]
async fn a_push_tells_the_apps_that_listen_with_a_signed_delivery() {
    let world = World::start().await;
    let github = &world.github;
    github.push(
        "acme/app",
        "feature",
        Commit::new("Change").write("lib/a.dart", "a\n"),
    );
    let opened = github.open_pull("acme/app", PullRequest::new("Add a", "feature", "main"));
    assert_eq!(opened.webhooks[0].payload["action"], "opened");

    let pushed = github.push(
        "acme/app",
        "feature",
        Commit::new("Rename\n\nAnd edit.")
            .remove("lib/a.dart")
            .write("lib/b.dart", "a\n")
            .write("README.md", "# New\n")
            .login("mona"),
    );
    let events: Vec<(&str, &str)> = pushed
        .webhooks
        .iter()
        .map(|webhook| {
            (
                webhook.event.as_str(),
                webhook.payload["action"].as_str().unwrap_or(""),
            )
        })
        .collect();
    // The app writes checks, so GitHub asks it for a check suite as well.
    assert_eq!(
        events,
        [
            ("push", ""),
            ("check_suite", "requested"),
            ("pull_request", "synchronize")
        ]
    );

    let push = &pushed.webhooks[0].payload;
    assert_eq!(push["ref"], "refs/heads/feature");
    assert_eq!(push["after"], pushed.sha.as_str());
    assert_eq!(
        (&push["created"], &push["deleted"], &push["forced"]),
        (&json!(false), &json!(false), &json!(false))
    );
    assert_eq!(push["repository"]["full_name"], "acme/app");
    assert_eq!(push["installation"]["id"], world.installation);
    assert_eq!(push["sender"]["login"], "mona");
    let commit = &push["commits"][0];
    assert_eq!(commit["id"], pushed.sha.as_str());
    assert_eq!(commit["added"], json!(["lib/b.dart"]));
    assert_eq!(commit["removed"], json!(["lib/a.dart"]));
    assert_eq!(commit["modified"], json!(["README.md"]));
    assert_eq!(push["head_commit"]["message"], "Rename\n\nAnd edit.");

    let pull = &pushed.webhooks[2].payload;
    assert_eq!(pull["number"], opened.number);
    assert_eq!(pull["after"], pushed.sha.as_str());
    assert_eq!(pull["pull_request"]["head"]["sha"], pushed.sha.as_str());
    assert_eq!(
        pull["pull_request"]["base"]["repo"]["id"],
        push["repository"]["id"]
    );

    // The signature is the HMAC-SHA256 of the body with the app's secret.
    let secret = world.app.webhook_secret.as_deref().unwrap();
    let delivery = pushed.webhooks[0].signed(secret);
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let expected = format!(
        "sha256={}",
        hex::encode(ring::hmac::sign(&key, &delivery.body))
    );
    assert_eq!(
        delivery.header("X-Hub-Signature-256"),
        Some(expected.as_str())
    );
    assert_eq!(delivery.header("X-GitHub-Event"), Some("push"));
    assert_eq!(
        delivery.header("X-GitHub-Delivery"),
        Some(delivery.id.as_str())
    );
    assert_eq!(delivery.header("Content-Type"), Some("application/json"));
    assert!(
        delivery
            .header("User-Agent")
            .unwrap()
            .starts_with("GitHub-Hookshot/")
    );
    assert!(delivery.header("X-GitHub-Hook-ID").is_some());
    assert_eq!(
        serde_json::from_slice::<Value>(&delivery.body).unwrap(),
        *push
    );

    let deleted = github.delete_branch("acme/app", "feature");
    let gone = &deleted.webhooks[0].payload;
    assert_eq!(
        (&gone["deleted"], &gone["head_commit"]),
        (&json!(true), &Value::Null)
    );
    assert_eq!(gone["after"], "0000000000000000000000000000000000000000");
    let tagged = github.push_tag("acme/app", "v1.0.0", "main");
    assert_eq!(tagged.webhooks.len(), 1);
    assert_eq!(tagged.webhooks[0].payload["ref"], "refs/tags/v1.0.0");
    assert_eq!(tagged.webhooks[0].payload["created"], true);

    // A suspended installation hears of the suspension and of nothing after.
    let suspended = github.suspend(world.installation);
    assert_eq!(suspended[0].event, "installation");
    assert_eq!(suspended[0].payload["action"], "suspend");
    assert!(suspended[0].payload["installation"]["suspended_at"].is_string());
    let unheard = github.push("acme/app", "main", Commit::new("Quiet").write("q", "q"));
    assert!(unheard.webhooks.is_empty());
}

#[tokio::test]
async fn a_delivery_arrives_with_githubs_headers_and_installations_tell_of_their_repositories() {
    use std::sync::{Arc, Mutex};

    let world = World::start().await;
    type Received = Arc<Mutex<Vec<(axum::http::HeaderMap, Vec<u8>)>>>;
    let received: Received = Arc::default();
    let sink = received.clone();
    let router = axum::Router::new().route(
        "/v1/webhooks/github",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                sink.lock().unwrap().push((headers, body.to_vec()));
                async { "ok" }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!(
        "http://{}/v1/webhooks/github",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, router).await });

    world.github.create_repo("acme/site", true);
    let added = world.github.add_repos(world.installation, &["acme/site"]);
    assert_eq!(added[0].event, "installation_repositories");
    assert_eq!(added[0].payload["action"], "added");
    assert_eq!(
        added[0].payload["repositories_added"][0]["full_name"],
        "acme/site"
    );
    assert_eq!(
        added[0].payload["installation"]["repository_selection"],
        "selected"
    );
    let removed = world.github.remove_repos(world.installation, &["acme/app"]);
    assert_eq!(
        removed[0].payload["repositories_removed"][0]["full_name"],
        "acme/app"
    );
    let token = world.token().await;
    let listed = json_of(world.get(&token, "/installation/repositories").await).await;
    assert_eq!(listed["repositories"][0]["full_name"], "acme/site");
    assert_eq!(listed["total_count"], 1);

    let ping = world.github.ping(world.app.id).unwrap();
    assert_eq!(
        world.github.deliver(&url, &ping).await.unwrap().status(),
        200
    );
    let (headers, body) = received.lock().unwrap().pop().unwrap();
    assert_eq!(headers["x-github-event"], "ping");
    assert_eq!(
        headers["x-github-hook-installation-target-type"],
        "integration"
    );
    assert_eq!(
        headers["x-github-hook-installation-target-id"],
        world.app.id.to_string().as_str()
    );
    let secret = world.app.webhook_secret.as_deref().unwrap();
    let key = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, secret.as_bytes());
    let signature = headers["x-hub-signature-256"].to_str().unwrap();
    let signature = hex::decode(signature.strip_prefix("sha256=").unwrap()).unwrap();
    assert!(ring::hmac::verify(&key, &body, &signature).is_ok());
    assert!(serde_json::from_slice::<Value>(&body).unwrap()["zen"].is_string());

    // A delivery made by hand carries whatever it is given, signed the same way.
    let by_hand = world.github.webhook(
        "push",
        json!({ "ref": "refs/heads/main" }),
        "another-secret",
    );
    assert!(
        ring::hmac::verify(
            &key,
            &by_hand.body,
            &hex::decode(&by_hand.header("X-Hub-Signature-256").unwrap()[7..]).unwrap()
        )
        .is_err()
    );
    by_hand.send(&url).await.unwrap();
    by_hand.send(&url).await.unwrap();
    let received = received.lock().unwrap();
    assert_eq!(
        received[0].0["x-github-delivery"],
        received[1].0["x-github-delivery"]
    );
}

#[tokio::test]
async fn a_pushed_commit_can_keep_gits_name_and_come_without_a_git_author() {
    let world = World::start().await;
    let real = "0123456789abcdef0123456789abcdef01234567";
    let pushed = world.github.push_commits(
        "acme/app",
        "main",
        vec![
            Commit::new("From a real repository")
                .write("a.txt", "a")
                .sha(real),
            Commit::new("Unreadable author")
                .write("b.txt", "b")
                .without_git_author(),
        ],
    );
    let token = world.token().await;

    let by_name = world
        .get(&token, &format!("/repos/acme/app/commits/{real}"))
        .await;
    assert_eq!(
        json_of(by_name).await["commit"]["message"],
        "From a real repository"
    );
    let head = world
        .get(&token, &format!("/repos/acme/app/commits/{}", pushed.sha))
        .await;
    let head = json_of(head).await;
    assert_eq!(head["parents"][0]["sha"], real);
    assert_eq!(head["commit"]["author"], Value::Null);
    assert_eq!(head["commit"]["message"], "Unreadable author");
}
