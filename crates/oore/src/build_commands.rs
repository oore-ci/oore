//! The client that commands reach the daemon with, and the commands that do
//! more than run one operation of `oore-ops`: `oore build run --wait`,
//! `oore build watch` and `oore artifact download`.

use anyhow::Context;
use clap::Args;
use oore_contract::{ArtifactDownloadLinkResponse, Build};
use oore_ops::Op as _;
use oore_ops::build::{RunBuild, WaitForBuild};
use oore_ops::text::human_size;

use crate::cli_contract::{CliError, print_json, print_json_line};
use crate::{endpoint_http_client_builder, resolve_daemon_url, resolve_session_token};

/// Where to reach the daemon and how to sign in, shared by these commands.
#[derive(Debug, Default, Clone, Args)]
pub(crate) struct ApiConnectionArgs {
    /// Daemon URL. Falls back to OORE_URL, OORE_DAEMON_URL, the URL saved by
    /// `oore login`, then http://127.0.0.1:8787.
    #[arg(long = "url", visible_alias = "daemon-url", env = "OORE_URL")]
    pub(crate) daemon_url: Option<String>,

    /// API or session token. Falls back to OORE_TOKEN, OORE_SESSION_TOKEN,
    /// then the session saved by `oore login`.
    #[arg(long, env = "OORE_TOKEN")]
    pub(crate) token: Option<String>,
}

#[derive(Debug, Args)]
pub(crate) struct BuildRunArgs {
    #[command(flatten)]
    op: RunBuild,

    /// Follow the build to its result, like `oore build watch`, with the same
    /// exit codes. When the token must ask a person first, also wait for
    /// their answer instead of exiting 2.
    #[arg(long)]
    wait: bool,

    /// With --wait, also wait for the store's answer.
    #[arg(long, requires = "wait")]
    store: bool,

    /// With --wait, seconds between checks.
    #[arg(long, default_value = "10", requires = "wait", value_parser = clap::value_parser!(u64).range(2..=3600))]
    interval: u64,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the queued build as JSON. With --wait, print JSON lines as
    /// `oore build watch --json` does.
    #[arg(long, default_value = "false")]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct BuildWatchArgs {
    #[command(flatten)]
    op: WaitForBuild,

    /// Seconds between checks, when the daemon does not say that something
    /// changed.
    #[arg(long, default_value = "10", value_parser = clap::value_parser!(u64).range(2..=3600))]
    interval: u64,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print one JSON line per change, then the settled build.
    #[arg(long, default_value = "false")]
    json: bool,
}

/// An authenticated client for the daemon.
///
/// Every command family builds on this: `send` and friends turn a failed
/// answer into a [`CliError`] that carries the API's code and the shared
/// exit code (4 for 401 and 403, 5 for 404).
pub(crate) struct Api {
    pub(crate) client: reqwest::Client,
    pub(crate) daemon_url: String,
    token: String,
}

impl Api {
    /// The bearer token every call sends.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    pub(crate) fn connect(args: &ApiConnectionArgs) -> anyhow::Result<Self> {
        let daemon_url = resolve_daemon_url(args.daemon_url.as_deref())?;
        let token =
            resolve_session_token(args.token.as_deref(), &daemon_url)?.ok_or_else(|| {
                CliError::not_signed_in("not signed in")
                    .with_hint("Run `oore login`, or pass --token or set OORE_TOKEN.")
            })?;
        let client = endpoint_http_client_builder(&daemon_url)
            .build()
            .context("failed to build the API client")?;
        Ok(Self {
            client,
            daemon_url: daemon_url.trim_end_matches('/').to_string(),
            token,
        })
    }

    /// `path` on the daemon, such as `/v1/builds`.
    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.daemon_url)
    }

    /// A path built from segments, each one percent-encoded, so a name with
    /// a space or a slash stays one segment.
    pub(crate) fn url_with(&self, segments: &[&str]) -> anyhow::Result<String> {
        let mut url = url::Url::parse(&self.daemon_url)
            .with_context(|| format!("daemon URL {} is not valid", self.daemon_url))?;
        url.path_segments_mut()
            .map_err(|()| anyhow::anyhow!("daemon URL {} cannot have a path", self.daemon_url))?
            .pop_if_empty()
            .extend(segments);
        Ok(url.to_string())
    }

    /// GET `path` and parse the JSON answer.
    pub(crate) async fn get<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        what: &str,
    ) -> anyhow::Result<T> {
        self.send(self.client.get(self.url(path)), what).await
    }

    /// POST `body` as JSON to a full URL, such as one from `url_with`, and
    /// parse the JSON answer.
    pub(crate) async fn post_url<B: serde::Serialize + ?Sized, T: serde::de::DeserializeOwned>(
        &self,
        url: String,
        body: &B,
        what: &str,
    ) -> anyhow::Result<T> {
        self.send(self.client.post(url).json(body), what).await
    }

    /// Sends a request signed in, returning the raw answer whatever its
    /// status.
    pub(crate) async fn execute(
        &self,
        request: reqwest::RequestBuilder,
    ) -> anyhow::Result<reqwest::Response> {
        request
            .bearer_auth(&self.token)
            .send()
            .await
            .with_context(|| format!("failed to reach daemon at {}", self.daemon_url))
    }

    pub(crate) async fn send<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        what: &str,
    ) -> anyhow::Result<T> {
        let response = self.execute(request).await?;
        let status = response.status();
        if status == reqwest::StatusCode::ACCEPTED {
            return self.settle_accepted(response, what).await;
        }
        if status.is_success() {
            return response
                .json()
                .await
                .with_context(|| format!("failed to parse the {what} response"));
        }
        Err(api_failure(response, what).await.into())
    }

    /// A 202 answer: an approval request ("ask a person first") waits for a
    /// person, or exits 2; anything else is parsed as usual.
    async fn settle_accepted<T: serde::de::DeserializeOwned>(
        &self,
        response: reqwest::Response,
        what: &str,
    ) -> anyhow::Result<T> {
        let text = response
            .text()
            .await
            .with_context(|| format!("failed to read the {what} response"))?;
        let (status, text) = match crate::approval_wait::pending_approval(202, &text) {
            Some(approval) => crate::approval_wait::settle(self, approval).await?,
            None => (202, text),
        };
        if (200..300).contains(&status) {
            return serde_json::from_str(&text)
                .with_context(|| format!("failed to parse the {what} response"));
        }
        Err(CliError::from_api(status, what, &text).into())
    }

    /// Like `send`, but `None` when the session's role may not read it.
    pub(crate) async fn send_unless_forbidden<T: serde::de::DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        what: &str,
    ) -> anyhow::Result<Option<T>> {
        let response = self.execute(request).await?;
        let status = response.status();
        if status == reqwest::StatusCode::FORBIDDEN {
            return Ok(None);
        }
        if status.is_success() {
            return response
                .json()
                .await
                .map(Some)
                .with_context(|| format!("failed to parse the {what} response"));
        }
        Err(api_failure(response, what).await.into())
    }
}

/// The [`CliError`] for an answer that was not a success.
pub(crate) async fn api_failure(response: reqwest::Response, what: &str) -> CliError {
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    CliError::from_api(status, what, &body)
}

pub(crate) async fn handle_build_run(args: BuildRunArgs) -> anyhow::Result<()> {
    crate::approval_wait::wait_for_approval(args.wait);
    let api = Api::connect(&args.connection)?;
    let queued = crate::ops::answer(&api, &args.op).await?;
    match (args.json, args.wait) {
        (true, false) => print_json(&queued)?,
        (true, true) => print_json_line(&RunEvent::Queued {
            build: &queued.build,
        })?,
        (false, _) => print!("{}", args.op.text(&queued)),
    }
    if !args.wait {
        return Ok(());
    }
    let op = WaitForBuild {
        build_id: queued.build.id.parse().map_err(anyhow::Error::msg)?,
        store: args.store,
        timeout_seconds: None,
    };
    let interval = std::time::Duration::from_secs(args.interval);
    crate::ops::follow(&api, &op, interval, args.json).await
}

pub(crate) async fn handle_build_watch(args: BuildWatchArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let interval = std::time::Duration::from_secs(args.interval);
    crate::ops::follow(&api, &args.op, interval, args.json).await
}

/// What `oore build run --wait --json` prints first.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum RunEvent<'a> {
    Queued { build: &'a Build },
}

#[derive(Debug, Args)]
pub(crate) struct ArtifactArgs {
    #[command(subcommand)]
    pub(crate) command: ArtifactSubcommand,
}

#[derive(Debug, clap::Subcommand)]
pub(crate) enum ArtifactSubcommand {
    /// Download one build file, by the ID `oore build artifacts` prints.
    Download(ArtifactDownloadArgs),
}

#[derive(Debug, Args)]
pub(crate) struct ArtifactDownloadArgs {
    /// The artifact to download.
    artifact_id: String,

    /// Where to write the file. `-` writes it to standard output. Without it
    /// the file keeps its name and goes into this folder.
    #[arg(long, short = 'o', value_name = "PATH")]
    output: Option<std::path::PathBuf>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print where the file went as JSON.
    #[arg(long)]
    json: bool,
}

/// The name the server gives a download, without any folder in it.
fn file_name(response: &reqwest::Response) -> Option<String> {
    let header = response.headers().get(reqwest::header::CONTENT_DISPOSITION);
    let named = header
        .and_then(|value| value.to_str().ok()?.split_once("filename="))
        .map(|(_, name)| name.split(';').next().unwrap_or_default());
    let name = named.or_else(|| response.url().path_segments()?.next_back())?;
    let name = std::path::Path::new(name.trim().trim_matches('"')).file_name()?;
    Some(name.to_str()?.to_string())
}

pub(crate) async fn handle_artifact_download(args: ArtifactDownloadArgs) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;
    let api = Api::connect(&args.connection)?;
    let artifact_id = args.artifact_id.trim().to_string();
    let path = api.url_with(&["v1", "artifacts", &artifact_id, "download-link"])?;
    let link: ArtifactDownloadLinkResponse =
        api.send(api.client.post(path), "download link").await?;
    let base = url::Url::parse(&format!("{}/", api.daemon_url))?;
    let url = base
        .join(&link.download_url)
        .context("the daemon gave a download link that is not a URL")?;
    // The link carries its own short-lived token. Send nothing else to a
    // host that is not the daemon.
    let same_host = url.origin() == base.origin();
    let client = if same_host {
        api.client.clone()
    } else {
        reqwest::Client::new()
    };
    let mut response = client
        .get(url.clone())
        .send()
        .await
        .with_context(|| format!("failed to download {url}"))?;
    if !response.status().is_success() {
        return Err(crate::build_commands::api_failure(response, "download")
            .await
            .into());
    }
    let output = match args.output {
        Some(output) => output,
        None => {
            let name = std::path::PathBuf::from(file_name(&response).unwrap_or(args.artifact_id));
            if name.exists() {
                return Err(
                    CliError::usage(format!("{} is already here", name.display()))
                        .with_hint("Pass --output to write the file somewhere else.")
                        .into(),
                );
            }
            name
        }
    };
    let to_stdout = output.as_os_str() == "-";
    let mut written: u64 = 0;
    if to_stdout {
        let mut stdout = tokio::io::stdout();
        while let Some(bytes) = response.chunk().await.context("the download was cut")? {
            stdout.write_all(&bytes).await?;
        }
        stdout.flush().await?;
        return Ok(());
    }
    let staged = {
        let mut name = output.as_os_str().to_owned();
        name.push(format!(".{}.oore-download", std::process::id()));
        std::path::PathBuf::from(name)
    };
    let mut file = tokio::fs::File::create(&staged)
        .await
        .with_context(|| format!("failed to create {}", staged.display()))?;
    while let Some(bytes) = response.chunk().await.context("the download was cut")? {
        file.write_all(&bytes).await?;
        written += bytes.len() as u64;
    }
    file.flush().await?;
    drop(file);
    tokio::fs::rename(&staged, &output)
        .await
        .with_context(|| format!("failed to write {}", output.display()))?;
    if args.json {
        return print_json(&serde_json::json!({
            "artifact_id": artifact_id,
            "path": output,
            "bytes": written,
        }));
    }
    println!(
        "Saved {} ({})",
        output.display(),
        human_size(i64::try_from(written).ok())
    );
    Ok(())
}
