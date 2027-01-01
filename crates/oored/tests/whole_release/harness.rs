//! Runs the real `oored` and a real `oore runner` as child processes, each
//! test with its own: its own folder, its own port, its own logs.
//!
//! Nothing a child writes leaves the test's folder. Every path the daemon,
//! the CLI and the runner derive from the environment points into it:
//!
//! - the daemon's database, key, artifacts and management socket follow
//!   `OORED_DATA_DIR` and `OORE_SETUP_STATE_FILE`;
//! - the runner's `runner.json` follows `OORE_INSTALL_ROOT`;
//! - the runner's caches follow `OORE_RUNNER_CACHE_DIR`;
//! - build workspaces follow `XDG_CACHE_HOME` on Linux and `TMPDIR` on macOS;
//! - everything else (`~/.oore`, `~/.gradle`, the CLI's config) follows `HOME`.
//!
//! The children start with an empty environment plus these, so a variable of
//! the developer's shell cannot leak in. They also get a proxy that refuses
//! every connection: a call to a real outside service fails at once instead
//! of leaving the machine. Loopback, where the stand-ins live, skips it.

use std::ffi::OsString;
use std::fs::{self, File};
use std::future::Future;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use sqlx::Connection;
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqliteSynchronous};

use crate::api::Api;

/// How long a wait may take before the test fails. Generous on purpose: the
/// waits poll, so a healthy run never comes near it.
pub const DEADLINE: Duration = Duration::from_secs(180);
/// The pause between two looks at something a test waits for.
const POLL: Duration = Duration::from_millis(20);
/// How many lines of each child's log a failed test prints.
const LOG_TAIL_LINES: usize = 200;
/// Set to keep a test's folder (and say where it is) for a look afterwards.
const KEEP_ENV: &str = "OORE_WHOLE_RELEASE_KEEP";
/// The daemon's data folder inside the test's folder. The name is short
/// because the daemon's management socket lives below it, and a socket path
/// has room for about 100 bytes (macOS temp folders are long already).
const DATA_DIR: &str = "data";
/// A proxy address nothing listens on.
const NO_WAY_OUT: &str = "http://127.0.0.1:9";

/// Asks `look` again and again until it has an answer. Panics, naming
/// `what`, once [`DEADLINE`] has passed.
pub async fn wait_for<T, F>(what: &str, mut look: impl FnMut() -> F) -> T
where
    F: Future<Output = Option<T>>,
{
    let started = Instant::now();
    loop {
        if let Some(found) = look().await {
            return found;
        }
        assert!(
            started.elapsed() < DEADLINE,
            "gave up after {DEADLINE:?} waiting for {what}"
        );
        tokio::time::sleep(POLL).await;
    }
}

/// The daemon binary, which Cargo builds for this test target.
fn oored_binary() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_oored"))
}

/// The `oore` binary (CLI and runner).
///
/// It belongs to another package, so Cargo gives this test no path to it.
/// It lands beside `oored` in `target/<profile>/`, and `cargo test
/// --workspace` has built it by the time these tests run. When only this
/// package was built (`cargo test -p oored`), it is built here, once per test
/// run. A copy that is there is used as it is, even when it is older than the
/// source: run `cargo build -p oore` after changing the CLI or the runner.
fn oore_binary() -> &'static Path {
    static BINARY: OnceLock<PathBuf> = OnceLock::new();
    BINARY.get_or_init(|| {
        let profile_dir = oored_binary()
            .parent()
            .expect("the oored binary is in a folder");
        let binary = profile_dir.join("oore");
        if !binary.is_file() {
            let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
            let mut build = Command::new(cargo);
            build
                .args(["build", "-p", "oore", "--locked"])
                .current_dir(workspace);
            if profile_dir
                .file_name()
                .is_some_and(|name| name == "release")
            {
                build.arg("--release");
            }
            let status = build.status().expect("run cargo build -p oore");
            assert!(status.success(), "cargo build -p oore failed");
            assert!(
                binary.is_file(),
                "cargo build -p oore left no binary at {}",
                binary.display()
            );
        }
        binary
    })
}

/// Runs both binaries once before any test spawns them. On macOS the system
/// checks a freshly linked binary on its first run, and many tests starting
/// it at the same moment wait on each other.
fn warm_up_binaries() {
    static WARMED: OnceLock<()> = OnceLock::new();
    WARMED.get_or_init(|| {
        for (binary, arg) in [(oored_binary(), "version"), (oore_binary(), "--version")] {
            let _ = Command::new(binary)
                .arg(arg)
                .env_clear()
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    });
}

/// A database with every migration applied and nothing in it, made once for
/// each test program. Hundreds of daemons start here, and replaying the
/// migrations took most of each start.
async fn migrated_database() -> &'static [u8] {
    static BYTES: tokio::sync::OnceCell<Vec<u8>> = tokio::sync::OnceCell::const_new();
    BYTES
        .get_or_init(|| async {
            let dir = tempfile::tempdir().expect("create a folder for the database");
            let path = dir.path().join("oore.db");
            let options = SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .journal_mode(SqliteJournalMode::Delete)
                .synchronous(SqliteSynchronous::Off);
            let mut database = SqliteConnection::connect_with(&options)
                .await
                .expect("open the database");
            sqlx::migrate!("./migrations")
                .run(&mut database)
                .await
                .expect("migrate the database");
            database.close().await.expect("close the database");
            fs::read(path).expect("read the migrated database")
        })
        .await
}

/// A free loopback port. Another process could take it before the daemon
/// binds it. The daemon then ends, and [`Oore::start_with`] tries again with
/// a new one.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .expect("bind a free loopback port")
        .port()
}

/// The last lines of a child's log.
fn log_tail(path: &Path) -> String {
    let text = fs::read_to_string(path).unwrap_or_else(|error| format!("(no log: {error})"));
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n")
}

/// A child process whose output goes to a file. Killed when dropped.
struct Proc {
    name: String,
    child: Child,
    log: PathBuf,
}

impl Proc {
    /// Starts `command` with its output in `log`.
    fn spawn(name: &str, mut command: Command, log: PathBuf) -> Self {
        let out = File::create(&log).expect("create a log file");
        let err = out.try_clone().expect("share the log file");
        let child = command
            .stdin(Stdio::null())
            .stdout(out)
            .stderr(err)
            .spawn()
            .unwrap_or_else(|error| panic!("failed to start {name}: {error}"));
        Self {
            name: name.to_string(),
            child,
            log,
        }
    }

    /// Whether the process has ended by itself.
    fn has_exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A runner that joined the daemon and is online.
#[derive(Debug, Clone)]
pub struct Runner {
    pub id: String,
    pub name: String,
    /// A folder that comes first on the runner's `PATH`. A test puts a
    /// stand-in for a tool the runner shells out to here, such as `xcrun`.
    #[allow(dead_code, reason = "for the App Store upload tests to come")]
    pub tools_dir: PathBuf,
}

/// One test's Oore: a daemon, the runners started for it, and the folder
/// they live in. Dropping it stops them and deletes the folder; when the
/// test is failing, it prints their logs first.
pub struct Oore {
    /// `http://127.0.0.1:<port>`.
    pub url: String,
    daemon: Proc,
    runners: Mutex<Vec<Proc>>,
    /// The variables that point a child at the stand-ins.
    stand_in_env: Vec<(String, String)>,
    /// Deleted last, after the children that write into it have stopped.
    dir: Option<tempfile::TempDir>,
}

impl Oore {
    /// A fresh daemon that reaches no outside service, not yet set up.
    pub async fn start() -> Self {
        Self::start_with(&[]).await
    }

    /// A fresh daemon, not yet set up, with `stand_in_env` (from
    /// `World::env()`, or one stand-in's variable) in its environment and in
    /// the environment of every runner started for it.
    pub async fn start_with(stand_in_env: &[(&str, String)]) -> Self {
        Self::start_on(Some(migrated_database().await), stand_in_env).await
    }

    /// A fresh daemon that makes its own database, as on a first install.
    #[allow(dead_code, reason = "one test program checks the first install")]
    pub async fn start_from_nothing() -> Self {
        Self::start_on(None, &[]).await
    }

    async fn start_on(database: Option<&[u8]>, stand_in_env: &[(&str, String)]) -> Self {
        warm_up_binaries();
        let dir = tempfile::Builder::new()
            .prefix("wr-")
            .tempdir()
            .expect("create the test's folder");
        // The daemon resolves the repository paths it is given, so name the
        // folder the way it will (on macOS the temp folder is a link).
        let root = fs::canonicalize(dir.path()).expect("resolve the test's folder");
        let stand_in_env: Vec<(String, String)> = stand_in_env
            .iter()
            .map(|(key, value)| (key.to_string(), value.clone()))
            .collect();

        if let Some(database) = database {
            let data = root.join(DATA_DIR);
            fs::create_dir(&data).expect("create the data folder");
            fs::write(data.join("oore.db"), database).expect("write the database");
        }

        for _attempt in 0..5 {
            let port = free_port();
            let url = format!("http://127.0.0.1:{port}");
            let mut command = Command::new(oored_binary());
            command.args(["run", "--listen", &format!("127.0.0.1:{port}")]);
            child_env(&mut command, &root, "daemon", &stand_in_env);
            let mut daemon = Proc::spawn("oored", command, root.join("oored.log"));
            if daemon_is_ready(&mut daemon, &url).await {
                let oore = Self {
                    url,
                    daemon,
                    runners: Mutex::new(Vec::new()),
                    stand_in_env,
                    dir: Some(dir),
                };
                // The daemon moves the socket to /tmp/oore-<uid>/ when its
                // path is too long for the system, which this must not allow.
                assert!(
                    oore.data_dir().join("run/oored-management.sock").exists(),
                    "the daemon put its management socket outside {}",
                    oore.root().display()
                );
                return oore;
            }
            // Most likely the port was taken in between: the log says so.
            eprintln!(
                "oored did not come up on port {port}; trying another port\n{}",
                log_tail(&daemon.log)
            );
        }
        panic!("oored did not come up after 5 tries");
    }

    /// The test's folder.
    pub fn root(&self) -> PathBuf {
        let dir = self.dir.as_ref().expect("the test's folder is still there");
        fs::canonicalize(dir.path()).expect("resolve the test's folder")
    }

    /// A new, empty folder inside the test's folder.
    pub fn new_dir(&self, name: &str) -> PathBuf {
        let path = self.root().join(name);
        fs::create_dir_all(&path).expect("create a folder for the test");
        path
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root().join(DATA_DIR)
    }

    /// The API with nobody signed in.
    pub fn api(&self) -> Api {
        Api::new(&self.url, None)
    }

    /// Signs in as the owner the way `oore login` does on the machine that
    /// runs Oore: one passwordless call from loopback, which also finishes
    /// the setup of a fresh Local Only daemon with `owner@local` as owner.
    pub async fn sign_in_owner(&self) -> Api {
        self.api().local_login(None).await
    }

    /// Sets a fresh daemon up the way the setup page does with the token
    /// that `oore setup token` prints: verify the token, pick Local Only,
    /// name the owner, complete. Then signs in as that owner.
    pub async fn set_up_with_token(&self, owner_email: &str) -> Api {
        let minted = self
            .oore_cli("daemon", &["setup", "token", "--ttl", "15m", "--json"])
            .await;
        let token = minted["token"]
            .as_str()
            .unwrap_or_else(|| panic!("`oore setup token` printed no token: {minted}"));
        let api = self.api();
        let session = api.verify_setup_token(token).await;
        session.choose_local_only().await;
        session.create_local_owner(owner_email).await;
        session.complete_setup().await;
        api.local_login(Some(owner_email)).await
    }

    /// Runs `oore <args>` to its end in the environment of `home` and returns
    /// the JSON it printed, or `Null` when it printed something else. Panics
    /// if the command fails.
    pub async fn oore_cli(&self, home: &str, args: &[&str]) -> Value {
        let output = self.run_oore_cli(home, args).await;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "oore {args:?} failed ({})\nstdout: {stdout}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        // Some commands print prose before their JSON result.
        stdout
            .find('{')
            .and_then(|start| serde_json::from_str(&stdout[start..]).ok())
            .unwrap_or(Value::Null)
    }

    /// Runs `oore <args>` like [`Self::oore_cli`], for a command that may fail.
    pub async fn run_oore_cli(&self, home: &str, args: &[&str]) -> Output {
        let mut command = Command::new(oore_binary());
        command.args(args);
        child_env(&mut command, &self.root(), home, &self.stand_in_env);
        command.env("OORE_DAEMON_URL", &self.url);
        tokio::process::Command::from(command)
            .stdin(Stdio::null())
            .output()
            .await
            .unwrap_or_else(|error| panic!("failed to run oore {args:?}: {error}"))
    }

    /// Registers a runner with `oore runner register`, starts it with `oore
    /// runner start`, and waits until the daemon shows it online. `owner`
    /// must be an owner or admin; the runner registers with its token.
    pub async fn start_runner(&self, owner: &Api, name: &str) -> Runner {
        let home = format!("runner-{name}");
        let token = owner.token().expect("a signed-in API registers the runner");
        self.oore_cli(
            &home,
            &[
                "runner",
                "register",
                "--daemon-url",
                &self.url,
                "--token",
                token,
                "--name",
                name,
            ],
        )
        .await;
        let root = self.root();
        let config = root.join(&home).join("install/runner.json");
        let registered: Value = serde_json::from_str(
            &fs::read_to_string(&config).expect("`oore runner register` wrote runner.json"),
        )
        .expect("runner.json is JSON");
        let id = registered["runner_id"]
            .as_str()
            .expect("runner.json names the runner")
            .to_string();

        let mut command = Command::new(oore_binary());
        command.args(["runner", "start", "--config"]).arg(&config);
        child_env(&mut command, &root, &home, &self.stand_in_env);
        let log = root.join(format!("{home}.log"));
        let runner = Proc::spawn(&format!("runner {name}"), command, log);
        self.runners.lock().unwrap().push(runner);

        wait_for(&format!("runner {name} to be online"), || async {
            assert!(
                !self.runner_has_exited(name),
                "runner {name} stopped before it came online"
            );
            let runner = owner.runner(&id).await?;
            (runner["status"] == "online").then_some(())
        })
        .await;
        Runner {
            id,
            name: name.to_string(),
            tools_dir: tools_dir(&root, &home),
        }
    }

    fn runner_has_exited(&self, name: &str) -> bool {
        let wanted = format!("runner {name}");
        self.runners
            .lock()
            .unwrap()
            .iter_mut()
            .any(|runner| runner.name == wanted && runner.has_exited())
    }
}

impl Drop for Oore {
    fn drop(&mut self) {
        // Runners first, so none of them reports to a daemon that is gone.
        let mut runners =
            std::mem::take(&mut *self.runners.lock().unwrap_or_else(|e| e.into_inner()));
        for runner in &mut runners {
            runner.stop();
        }
        self.daemon.stop();
        if std::thread::panicking() {
            for process in std::iter::once(&self.daemon).chain(&runners) {
                eprintln!(
                    "\n----- {} (last {LOG_TAIL_LINES} lines of {}) -----\n{}",
                    process.name,
                    process.log.display(),
                    log_tail(&process.log)
                );
            }
        }
        if std::env::var_os(KEEP_ENV).is_some()
            && let Some(dir) = self.dir.take()
        {
            eprintln!("kept the test's folder: {}", dir.keep().display());
        }
    }
}

/// Waits until the daemon answers `/readyz`, which it does once its database
/// and key are loaded. `false` if the process ended first.
async fn daemon_is_ready(daemon: &mut Proc, url: &str) -> bool {
    let api = Api::new(url, None);
    let started = Instant::now();
    loop {
        if daemon.has_exited() {
            return false;
        }
        // The port was free when it was picked, not when the daemon bound
        // it. A daemon of another test can hold it by now and answer here,
        // so wait until this one says that it has the port.
        if holds_its_port(&daemon.log) && api.is_ready().await {
            return true;
        }
        assert!(
            started.elapsed() < DEADLINE,
            "oored was not ready after {DEADLINE:?}\n{}",
            log_tail(&daemon.log)
        );
        tokio::time::sleep(POLL).await;
    }
}

/// Whether the daemon whose output is in `log` has bound its port.
fn holds_its_port(log: &Path) -> bool {
    fs::read_to_string(log).is_ok_and(|text| text.contains("oored is listening"))
}

fn tools_dir(root: &Path, home: &str) -> PathBuf {
    root.join(home).join("tools")
}

/// Gives `command` an environment in which every path Oore derives lies in
/// `<root>/<home>/`, and nothing else from the test's own environment but
/// `PATH`.
fn child_env(command: &mut Command, root: &Path, home: &str, stand_in_env: &[(String, String)]) {
    let base = root.join(home);
    let dir = |name: &str| {
        let path = base.join(name);
        fs::create_dir_all(&path).expect("create a folder for a child process");
        path
    };
    let tools = tools_dir(root, home);
    fs::create_dir_all(&tools).expect("create the tools folder");
    let mut path = OsString::from(&tools);
    if let Some(inherited) = std::env::var_os("PATH") {
        path.push(":");
        path.push(inherited);
    }
    // One daemon per test folder: the CLI and the runner find its database,
    // and through it its management socket, by the same variables it uses.
    let data = root.join(DATA_DIR);
    command
        .env_clear()
        .env("PATH", path)
        .env("HOME", dir("home"))
        .env("TMPDIR", dir("tmp"))
        .env("XDG_CACHE_HOME", dir("home/.cache"))
        .env("XDG_CONFIG_HOME", dir("home/.config"))
        .env("XDG_DATA_HOME", dir("home/.local/share"))
        .env("OORED_DATA_DIR", &data)
        .env("OORE_SETUP_STATE_FILE", data.join("oore.db"))
        .env("OORE_INSTALL_ROOT", dir("install"))
        .env("OORE_CONFIG_FILE", base.join("cli-config.json"))
        .env("OORE_RUNNER_CACHE_DIR", dir("runner-caches"))
        // No setting of the developer's git reaches a checkout.
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("RUST_LOG", "info")
        .env("NO_COLOR", "1")
        .env("HTTP_PROXY", NO_WAY_OUT)
        .env("HTTPS_PROXY", NO_WAY_OUT)
        .env("http_proxy", NO_WAY_OUT)
        .env("https_proxy", NO_WAY_OUT)
        .env("NO_PROXY", "127.0.0.1,localhost,::1")
        .env("no_proxy", "127.0.0.1,localhost,::1")
        .current_dir(&base);
    for (key, value) in stand_in_env {
        command.env(key, value);
    }
}
