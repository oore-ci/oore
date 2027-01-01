//! `oore app add` and `oore store`: bring an app into Oore and connect it to
//! the stores, with a key file or a key that Oore already has.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use base64::Engine as _;
use clap::{Args, Subcommand, ValueEnum};
use oore_contract::{
    AppStoreConnectKeyResponse, CreateProjectResponse, Credential, CredentialKind,
    ListCredentialsResponse, ListPipelinesResponse, ListProjectsResponse,
    ListSourceRepositoriesResponse, Project, RepositoryConfigFilesResponse, SecretScope,
    StoreReadStatus,
};
use serde_json::{Value, json};

use crate::admin_api::{api_url, call, confirm, decode, get, get_all, print_json, print_table};
use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::{CliError, exit};
use crate::ops;

/// The secret that holds a Google service account, as the web app names it.
const GOOGLE_SECRET: &str = "PLAY_SERVICE_ACCOUNT";
const FIREBASE_SECRET: &str = "FIREBASE_SERVICE_ACCOUNT";

#[derive(Debug, Args)]
pub(crate) struct AppAddArgs {
    /// The repository, such as zerodha/kite, or the path of a Git folder on
    /// the Oore Mac. Without it, the repository of the current folder.
    #[arg(value_name = "REPOSITORY|PATH")]
    source: Option<String>,

    /// The app's name. Without it, the repository's.
    #[arg(long)]
    name: Option<String>,

    /// The branch to build by default. Without it, the repository's own.
    #[arg(long)]
    branch: Option<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print `{"app", "pipelines"}` as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct StoreArgs {
    #[command(subcommand)]
    pub(crate) command: StoreSubcommand,
}

#[derive(Debug, Subcommand)]
pub(crate) enum StoreSubcommand {
    /// Show which stores an app is connected to, and what is wrong
    Status(StoreStatusArgs),
    /// Connect an app to Google Play, the App Store or Firebase
    Connect(Box<StoreConnectArgs>),
    /// Disconnect an app from a store. Its pipelines stop uploading there
    Disconnect(StoreDisconnectArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum StoreKind {
    GooglePlay,
    AppStore,
    Firebase,
}

impl StoreKind {
    fn title(self) -> &'static str {
        match self {
            Self::GooglePlay => "Google Play",
            Self::AppStore => "App Store",
            Self::Firebase => "Firebase",
        }
    }

    fn guide(self) -> &'static str {
        match self {
            Self::GooglePlay => "store-google-play",
            Self::AppStore => "store-app-store",
            Self::Firebase => "store-firebase",
        }
    }

    fn path(self) -> &'static [&'static str] {
        match self {
            Self::GooglePlay => &["stores", "google-play"],
            Self::AppStore => &["stores", "app-store"],
            Self::Firebase => &["firebase"],
        }
    }

    fn key_kind(self) -> CredentialKind {
        match self {
            Self::AppStore => CredentialKind::AppStoreConnectKey,
            Self::GooglePlay | Self::Firebase => CredentialKind::GoogleServiceAccount,
        }
    }

    fn url(self, api: &Api, app: &str) -> anyhow::Result<url::Url> {
        let path: Vec<&str> = ["projects", app]
            .into_iter()
            .chain(self.path().iter().copied())
            .collect();
        api_url(api, &path)
    }
}

#[derive(Debug, Args)]
pub(crate) struct StoreStatusArgs {
    /// The app, by name or ID. Not needed in a clone of its repository.
    #[arg(long)]
    app: Option<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the connections as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct StoreConnectArgs {
    #[arg(value_enum)]
    store: StoreKind,

    /// The app, by name or ID. Not needed in a clone of its repository.
    #[arg(long)]
    app: Option<String>,

    /// A new key: the service account's .json for Google Play and Firebase,
    /// or the App Store Connect key's .p8. Without it, a key Oore already has
    /// is used.
    #[arg(long, value_name = "FILE")]
    key: Option<PathBuf>,

    /// With --key, let every app use the key.
    #[arg(long, requires = "key")]
    shared: bool,

    /// Which saved key to use, by its name, email or key ID, when there are
    /// several.
    #[arg(long, value_name = "NAME", conflicts_with = "key")]
    account: Option<String>,

    /// App Store: the key's ID. Read from the file name AuthKey_<ID>.p8 when
    /// left out.
    #[arg(long, value_name = "ID", requires = "key")]
    key_id: Option<String>,

    /// App Store: the issuer ID, shown above the keys in App Store Connect.
    #[arg(long, value_name = "ID", requires = "key")]
    issuer_id: Option<String>,

    /// The app at the store: its package name on Google Play or its bundle ID
    /// on the App Store. Oore reads it from the last build when left out.
    #[arg(long, value_name = "PACKAGE")]
    package: Option<String>,

    /// Google Play: the bucket with the account's monthly reports, as "Copy
    /// Cloud Storage URI" in Play Console gives it. Oore reads the devices
    /// that have each version installed from it. "" forgets a saved one.
    #[arg(long, value_name = "URI")]
    reports_bucket: Option<String>,

    /// Firebase: the Android app's ID, such as 1:123:android:abc.
    #[arg(long, value_name = "ID")]
    android_app_id: Option<String>,

    /// Firebase: the iOS app's ID, such as 1:123:ios:abc.
    #[arg(long, value_name = "ID")]
    ios_app_id: Option<String>,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the connection as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct StoreDisconnectArgs {
    #[arg(value_enum)]
    store: StoreKind,

    /// The app, by name or ID. Not needed in a clone of its repository.
    #[arg(long)]
    app: Option<String>,

    /// Disconnect without asking. Required when no terminal is attached.
    #[arg(long, short = 'y')]
    yes: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Print the answer as JSON.
    #[arg(long)]
    json: bool,
}

/// Where the new app's code comes from.
enum Source {
    Folder(String),
    Repository { id: String, full_name: String },
}

/// A folder when it is one, else a connected repository.
async fn find_source(api: &Api, source: Option<&str>) -> anyhow::Result<Source> {
    let wanted = match source {
        Some(source) => source.trim().to_string(),
        None => crate::here::repository()
            .ok_or_else(|| {
                CliError::usage("this folder has no GitHub or GitLab repository, so name one")
                    .with_hint("Use `oore app add owner/name`, or the path of a Git folder on the Oore Mac.")
            })?
            .to_string(),
    };
    let is_path = wanted.starts_with(['/', '.', '~']) || Path::new(&wanted).is_dir();
    if source.is_some() && is_path {
        // A folder on another machine cannot be looked up here.
        let path = std::fs::canonicalize(&wanted).unwrap_or_else(|_| PathBuf::from(&wanted));
        return Ok(Source::Folder(path.display().to_string()));
    }
    let mut url = api_url(api, &["integration-repositories"])?;
    let name = wanted.rsplit('/').next().unwrap_or(&wanted);
    url.query_pairs_mut().append_pair("q", name);
    let list = get_all(api, url, "repositories", "repository list").await?;
    let list: ListSourceRepositoriesResponse = decode(&list, "repository list")?;
    let mut matches: Vec<_> = list
        .repositories
        .into_iter()
        .map(|source| source.repository)
        .filter(|repository| {
            let full = &repository.full_name;
            full.eq_ignore_ascii_case(&wanted)
                || full
                    .rsplit('/')
                    .next()
                    .is_some_and(|name| name.eq_ignore_ascii_case(&wanted))
        })
        .collect();
    match matches.len() {
        1 => {
            let repository = matches.remove(0);
            Ok(Source::Repository {
                id: repository.id,
                full_name: repository.full_name,
            })
        }
        0 => Err(CliError::new(
            exit::NOT_FOUND,
            "not_found",
            format!("Oore is not connected to a repository {wanted}"),
        )
        .with_hint(
            "Connect GitHub or GitLab under Settings > Git sources, or select Sync repositories there. \
             For a Git folder on the Oore Mac, give its path.",
        )
        .into()),
        _ => {
            let names: String = matches
                .iter()
                .map(|repository| format!("\n  {}", repository.full_name))
                .collect();
            Err(CliError::usage(format!("several repositories fit {wanted}:{names}")).into())
        }
    }
}

/// The app that a repository already has: the one called `name`, or its
/// only one when no name is given.
async fn app_of(
    api: &Api,
    repository_id: &str,
    name: Option<&str>,
) -> anyhow::Result<Option<Project>> {
    let url = api_url(api, &["projects"])?;
    let list = get_all(api, url, "projects", "app list").await?;
    let mut apps = decode::<ListProjectsResponse>(&list, "app list")?.projects;
    apps.retain(|app| app.repository_id.as_deref() == Some(repository_id));
    if let Some(name) = name {
        apps.retain(|app| app.name.eq_ignore_ascii_case(name));
        return Ok(apps.pop());
    }
    if apps.len() > 1 {
        let names: String = apps.iter().map(|app| format!("\n  {}", app.name)).collect();
        return Err(
            CliError::usage(format!("Oore has several apps of this repository:{names}"))
                .with_hint("Pass --name to add another one.")
                .into(),
        );
    }
    Ok(apps.pop())
}

/// The ID Oore gave a Git folder when an app was first added from it.
async fn folder_repository_id(api: &Api, path: &str) -> anyhow::Result<Option<String>> {
    let mut url = api_url(api, &["integration-repositories"])?;
    let name = path.rsplit('/').next().unwrap_or(path);
    url.query_pairs_mut().append_pair("q", name);
    let list = get_all(api, url, "repositories", "repository list").await?;
    let list: ListSourceRepositoriesResponse = decode(&list, "repository list")?;
    Ok(list
        .repositories
        .into_iter()
        .map(|source| source.repository)
        .find(|repository| repository.external_id == path)
        .map(|repository| repository.id))
}

pub(crate) async fn handle_app_add(args: AppAddArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let source = find_source(&api, args.source.as_deref()).await?;
    let (mut body, from) = match &source {
        Source::Folder(path) => (json!({"local_repository_path": path}), path),
        Source::Repository { id, full_name } => (json!({"repository_id": id}), full_name),
    };
    let name = args
        .name
        .as_deref()
        .map(str::trim)
        .or_else(|| from.rsplit('/').next());
    body["name"] = json!(name);
    if let Some(branch) = &args.branch {
        body["default_branch"] = json!(branch);
    }
    // Adding it again, such as after committing its first Oore file, reads the
    // repository again. Another name adds a second app of one repository.
    let repository_id = match &source {
        Source::Repository { id, .. } => Some(id.clone()),
        Source::Folder(path) => folder_repository_id(&api, path).await?,
    };
    let known = match &repository_id {
        Some(id) => app_of(&api, id, args.name.as_deref().map(str::trim)).await?,
        None => None,
    };
    let is_new = known.is_none();
    let app = match known {
        Some(app) => app,
        None => {
            let url = api_url(&api, &["projects"])?;
            let created = call(&api, reqwest::Method::POST, url, Some(&body), "app").await?;
            decode::<CreateProjectResponse>(&created, "app")?.project
        }
    };

    // Reads the files now, so the pipelines can be named below.
    let refresh = ["projects", &app.id, "repository-config-files", "refresh"];
    let read = call(
        &api,
        reqwest::Method::POST,
        api_url(&api, &refresh)?,
        None,
        "read of the repository",
    )
    .await;
    let problem = match &read {
        Ok(files) => match files["error"].as_str() {
            Some(error) => Some(error.to_string()),
            None => broken_files(&decode(files, "config files")?),
        },
        Err(error) => Some(error.to_string()),
    };
    let url = api_url(&api, &["projects", &app.id, "pipelines"])?;
    let pipelines = get(&api, url, "pipeline list").await?;
    if args.json {
        return print_json(&json!({
            "app": app,
            "pipelines": pipelines["pipelines"],
            "problem": problem,
        }));
    }
    match is_new {
        true => println!("Added {} from {from}.", app.name),
        false => println!("{} is in Oore already. Read {from} again.", app.name),
    }
    if let Some(problem) = &problem {
        println!("It has no pipeline yet: {problem}");
    }
    let pipelines: ListPipelinesResponse = decode(&pipelines, "pipeline list")?;
    for pipeline in &pipelines.pipelines {
        println!("  {}/{}  {}", app.name, pipeline.name, pipeline.config_path);
    }
    if pipelines.pipelines.is_empty() && problem.is_none() {
        println!(
            "It has no Oore file yet. Run `oore init` in the repository, commit and push, then `oore app add {from}` again."
        );
    }
    println!("Next: `oore next --app {}`", quoted(&app.name));
    Ok(())
}

/// What is wrong with the config files, unless one of them is fine.
fn broken_files(read: &RepositoryConfigFilesResponse) -> Option<String> {
    if read.files.iter().any(|file| file.valid) {
        return None;
    }
    let lines: String = read
        .files
        .iter()
        .flat_map(|file| {
            file.errors
                .iter()
                .map(move |error| format!("\n  {}: {error}", file.path))
        })
        .collect();
    (!lines.is_empty()).then(|| format!("fix these, commit and push.{lines}"))
}

/// A name as a shell takes it.
fn quoted(name: &str) -> String {
    if name.contains(char::is_whitespace) {
        format!("\"{name}\"")
    } else {
        name.to_string()
    }
}

pub(crate) async fn handle_store(args: StoreArgs) -> anyhow::Result<()> {
    match args.command {
        StoreSubcommand::Status(args) => status(args).await,
        StoreSubcommand::Connect(args) => connect(*args).await,
        StoreSubcommand::Disconnect(args) => disconnect(args).await,
    }
}

/// The app that is named, or that of the current repository.
async fn app(api: &Api, named: Option<&str>) -> anyhow::Result<oore_contract::Project> {
    let name = match named {
        Some(name) => name,
        None => {
            crate::here::repository().ok_or_else(|| CliError::usage("name the app with --app"))?
        }
    };
    oore_ops::app::resolve(api, name)
        .await
        .map_err(ops::into_cli)
}

fn problem(status: &Value) -> String {
    let Ok(status) = serde_json::from_value::<StoreReadStatus>(status.clone()) else {
        return String::new();
    };
    match status.problem {
        Some(problem) => match problem.fix_url {
            Some(url) => format!("{} Fix it at {url}", problem.message),
            None => problem.message,
        },
        None if status.reading => "reading the store now".into(),
        None if status.checked_at.is_none() => "not read yet".into(),
        None => "works".into(),
    }
}

/// One row for each connection of the app: store, app there, account, state.
fn connection_rows(stores: &Value, firebase: &Value) -> Vec<Vec<String>> {
    let text = |value: &Value| value.as_str().unwrap_or("-").to_string();
    let mut rows = Vec::new();
    let play = &stores["google_play"];
    if play.is_object() {
        rows.push(vec![
            "Google Play".into(),
            text(&play["package_name"]),
            text(&play["account"]),
            problem(&play["status"]),
        ]);
    }
    let apple = &stores["app_store"];
    if apple.is_object() {
        rows.push(vec![
            "App Store".into(),
            text(&apple["bundle_id"]),
            text(&apple["key"]["name"]),
            problem(&apple["status"]),
        ]);
    }
    let connection = &firebase["connection"];
    for app in connection["apps"].as_array().into_iter().flatten() {
        rows.push(vec![
            "Firebase".into(),
            text(&app["app_id"]),
            text(&connection["account"]),
            problem(&app["status"]),
        ]);
    }
    rows
}

async fn status(args: StoreStatusArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let app = app(&api, args.app.as_deref()).await?;
    let stores = stores(&api, &app.id).await?;
    let firebase = get(
        &api,
        StoreKind::Firebase.url(&api, &app.id)?,
        "Firebase connection",
    )
    .await?;
    if args.json {
        let mut all = stores;
        all["firebase"] = firebase["connection"].clone();
        return print_json(&all);
    }
    let rows = connection_rows(&stores, &firebase);
    if rows.is_empty() {
        println!("{} is not connected to a store.", app.name);
        println!("Connect one with `oore store connect google-play`, app-store or firebase.");
        return Ok(());
    }
    print_table(&["STORE", "APP THERE", "ACCOUNT", "STATE"], &rows);
    Ok(())
}

/// Saves a new key and returns its ID.
async fn save_key(
    api: &Api,
    args: &StoreConnectArgs,
    path: &Path,
    app: &str,
) -> anyhow::Result<String> {
    let bytes =
        std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let owner = (!args.shared).then_some(app);
    if args.store == StoreKind::AppStore {
        let file = path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let key_id = args
            .key_id
            .as_deref()
            .or_else(|| file.strip_prefix("AuthKey_"))
            .ok_or_else(|| CliError::usage("say which key it is with --key-id"))?;
        let issuer = args.issuer_id.as_deref().ok_or_else(|| {
            CliError::usage("an App Store Connect key needs --issuer-id")
                .with_hint("It stands above the keys at https://appstoreconnect.apple.com/access/integrations/api.")
        })?;
        let body = json!({
            "name": key_id,
            "key_id": key_id,
            "issuer_id": issuer,
            "private_key_base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
            "project_id": owner,
        });
        let url = api_url(api, &["app-store-connect-keys"])?;
        let saved = call(api, reqwest::Method::POST, url, Some(&body), "key").await?;
        return Ok(decode::<AppStoreConnectKeyResponse>(&saved, "key")?.key.id);
    }

    let key: Value = serde_json::from_slice(&bytes).unwrap_or_default();
    if key["type"] != "service_account" {
        return Err(CliError::usage(format!(
            "{} is not a service account key",
            path.display()
        ))
        .with_hint("Create one in the Google Cloud console: Service accounts > Keys > Add key > JSON.")
        .into());
    }
    let saved = credentials(api, app).await?;
    let base = match args.store {
        StoreKind::Firebase => FIREBASE_SECRET,
        _ => GOOGLE_SECRET,
    };
    let name = free_name(base, &saved);
    let scope: &[&str] = match owner {
        Some(app) => &["projects", app, "secrets"],
        None => &["secrets"],
    };
    let body = json!({"name": name, "value": String::from_utf8_lossy(&bytes)});
    call(
        api,
        reqwest::Method::POST,
        api_url(api, scope)?,
        Some(&body),
        "key",
    )
    .await?;
    let wanted = if args.shared {
        SecretScope::Instance
    } else {
        SecretScope::Project
    };
    credentials(api, app)
        .await?
        .into_iter()
        .find(|credential| credential.name == name && credential.scope == wanted)
        .map(|credential| credential.id)
        .context("the key was saved, but Oore does not list it")
}

/// The first of `NAME`, `NAME_2`, ... that no saved key has.
fn free_name(base: &str, saved: &[Credential]) -> String {
    let is_free = |name: &String| saved.iter().all(|credential| credential.name != *name);
    std::iter::once(base.to_string())
        .chain((2..).map(|number| format!("{base}_{number}")))
        .find(is_free)
        .unwrap_or_else(|| base.to_string())
}

async fn credentials(api: &Api, app: &str) -> anyhow::Result<Vec<Credential>> {
    let url = api_url(api, &["projects", app, "credentials"])?;
    let list = get(api, url, "saved keys").await?;
    Ok(decode::<ListCredentialsResponse>(&list, "saved keys")?.credentials)
}

/// The ID of the saved key to use: the named one, or the only one there is.
fn pick_key(
    store: StoreKind,
    named: Option<&str>,
    saved: Vec<Credential>,
) -> anyhow::Result<String> {
    let mut fitting: Vec<Credential> = saved
        .into_iter()
        .filter(|credential| credential.kind == store.key_kind())
        .filter(|credential| {
            named.is_none_or(|named| {
                credential.id == named
                    || credential.name.eq_ignore_ascii_case(named)
                    || credential
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.eq_ignore_ascii_case(named))
            })
        })
        .collect();
    if fitting.len() == 1 {
        return Ok(fitting.remove(0).id);
    }
    if fitting.is_empty() {
        let said = match named {
            Some(named) => format!("Oore has no {} key called {named}", store.title()),
            None => format!("Oore has no {} key yet", store.title()),
        };
        return Err(CliError::usage(said)
            .with_hint(format!(
                "Give the file with --key. `oore docs {}` says how to get one.",
                store.guide()
            ))
            .into());
    }
    let listed: String = fitting
        .iter()
        .map(|credential| {
            format!(
                "\n  {}  {}",
                credential.name,
                credential.detail.as_deref().unwrap_or_default()
            )
        })
        .collect();
    Err(CliError::usage(format!(
        "Oore has several keys for {}:{listed}",
        store.title()
    ))
    .with_hint("Pick one with --account.")
    .into())
}

async fn connect(args: StoreConnectArgs) -> anyhow::Result<()> {
    if args.store == StoreKind::Firebase
        && args.android_app_id.is_none()
        && args.ios_app_id.is_none()
    {
        return Err(
            CliError::usage("Firebase needs --android-app-id, --ios-app-id or both")
                .with_hint("They are in the Firebase console, under Project settings > Your apps.")
                .into(),
        );
    }
    if args.reports_bucket.is_some() && args.store != StoreKind::GooglePlay {
        return Err(CliError::usage("--reports-bucket is for google-play only").into());
    }
    let api = Api::connect(&args.connection)?;
    let app = app(&api, args.app.as_deref()).await?;
    // What the app has now: a change of one thing leaves the rest as it is.
    let connected = match args.store {
        StoreKind::Firebase => Value::Null,
        StoreKind::AppStore => stores(&api, &app.id).await?["app_store"].take(),
        StoreKind::GooglePlay => stores(&api, &app.id).await?["google_play"].take(),
    };
    let only_reports = args.reports_bucket.is_some()
        && args.key.is_none()
        && args.account.is_none()
        && connected.is_object();
    let key = match &args.key {
        Some(path) => save_key(&api, &args, path, &app.id).await?,
        // Another key would be another account, which nobody asked for.
        None if only_reports => connected["credential_id"]
            .as_str()
            .ok_or_else(|| {
                CliError::usage(format!("The key that {} used is gone", app.name)).with_hint(
                    "Name the account to use now with --account, or a new file with --key.",
                )
            })?
            .into(),
        None => pick_key(
            args.store,
            args.account.as_deref(),
            credentials(&api, &app.id).await?,
        )?,
    };
    let package = match (&args.package, args.store) {
        (Some(package), _) => json!(package),
        (None, StoreKind::Firebase) => Value::Null,
        (None, StoreKind::AppStore) => connected["bundle_id"].clone(),
        (None, StoreKind::GooglePlay) => connected["package_name"].clone(),
    };
    let body = match args.store {
        StoreKind::GooglePlay => json!({
            "credential_id": key,
            "package_name": package,
            "turn_on_uploads": !only_reports,
        }),
        StoreKind::AppStore => json!({"app_store_connect_key_id": key, "bundle_id": package}),
        StoreKind::Firebase => json!({
            "credential_id": key,
            "android_app_id": args.android_app_id,
            "ios_app_id": args.ios_app_id,
        }),
    };
    let mut body = body;
    if let Some(bucket) = &args.reports_bucket {
        body["reports_bucket"] = json!(bucket);
    }
    let url = args.store.url(&api, &app.id)?;
    let saved = call(
        &api,
        reqwest::Method::PUT,
        url.clone(),
        Some(&body),
        "store connection",
    )
    .await?;
    let refused = refusal(&api, &args, url, body).await?;
    if args.json {
        let mut answer = saved;
        answer["problem"] = json!(refused);
        return print_json(&answer);
    }
    let store = args.store.title();
    match refused {
        Some(problem) => {
            println!("Saved, but {store} does not answer for {} yet.", app.name);
            println!("{problem}");
        }
        None if args.store == StoreKind::Firebase => println!(
            "Connected {} to {store}. See what it reads: `oore store status --app {}`",
            app.name,
            quoted(&app.name)
        ),
        None => println!("Connected {} to {store}. The key works.", app.name),
    }
    if args.store != StoreKind::Firebase {
        println!(
            "Uploads start once the pipeline file has `publish`: `oore docs {}`",
            args.store.guide()
        );
    }
    Ok(())
}

/// The store connections of an app.
async fn stores(api: &Api, app_id: &str) -> anyhow::Result<Value> {
    let url = api_url(api, &["projects", app_id, "stores"])?;
    get(api, url, "store connections").await
}

/// What the store says against the connection just saved, in one line.
async fn refusal(
    api: &Api,
    args: &StoreConnectArgs,
    connection: reqwest::Url,
    mut body: Value,
) -> anyhow::Result<Option<String>> {
    if args.store == StoreKind::Firebase {
        return Ok(None);
    }
    if let Some(body) = body.as_object_mut() {
        body.remove("turn_on_uploads");
    }
    let mut url = connection;
    if let Ok(mut path) = url.path_segments_mut() {
        path.push("test");
    }
    let test = call(
        api,
        reqwest::Method::POST,
        url,
        Some(&body),
        "check of the store",
    )
    .await?;
    if test["ok"] == true {
        return Ok(None);
    }
    let status = json!({"reading": false, "problem": test["problem"]});
    let problem = match test["problem"].is_object() {
        true => problem(&status),
        false => test["message"].as_str().unwrap_or_default().to_string(),
    };
    Ok(Some(problem))
}

async fn disconnect(args: StoreDisconnectArgs) -> anyhow::Result<()> {
    let api = Api::connect(&args.connection)?;
    let app = app(&api, args.app.as_deref()).await?;
    let store = args.store.title();
    confirm(args.yes, &format!("Disconnect {} from {store}?", app.name))?;
    let url = args.store.url(&api, &app.id)?;
    let answer = call(&api, reqwest::Method::DELETE, url, None, "store connection").await?;
    if args.json {
        return print_json(&answer);
    }
    println!("Disconnected {} from {store}.", app.name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str, name: &str, kind: &str, detail: &str) -> Credential {
        serde_json::from_value(json!({
            "id": id, "name": name, "kind": kind, "detail": detail,
            "scope": "instance", "created_at": 0, "updated_at": 0,
        }))
        .unwrap()
    }

    #[test]
    fn the_only_fitting_key_needs_no_name() {
        let apple = key("c1", "TEAM", "app_store_connect_key", "ABC");
        let google = key(
            "c2",
            "PLAY_SERVICE_ACCOUNT",
            "google_service_account",
            "ci@x.iam",
        );
        let other = key(
            "c3",
            "FIREBASE_SERVICE_ACCOUNT",
            "google_service_account",
            "fb@x.iam",
        );

        let both = || vec![apple.clone(), google.clone()];
        assert_eq!(pick_key(StoreKind::GooglePlay, None, both()).unwrap(), "c2");
        assert_eq!(pick_key(StoreKind::AppStore, None, both()).unwrap(), "c1");

        let all = || vec![apple.clone(), google.clone(), other.clone()];
        let error = pick_key(StoreKind::GooglePlay, None, all()).unwrap_err();
        assert!(error.to_string().contains("ci@x.iam"), "{error}");
        assert_eq!(
            pick_key(StoreKind::GooglePlay, Some("fb@x.iam"), all()).unwrap(),
            "c3"
        );
        assert!(pick_key(StoreKind::AppStore, Some("nope"), all()).is_err());
        assert_eq!(
            free_name("PLAY_SERVICE_ACCOUNT", &all()),
            "PLAY_SERVICE_ACCOUNT_2"
        );
    }
}
