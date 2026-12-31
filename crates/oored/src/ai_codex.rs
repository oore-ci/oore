//! Asks a model on an organization's ChatGPT plan, through the Codex CLI.
//!
//! OpenAI lets automation use a ChatGPT Business or Enterprise plan with a
//! workspace access token, and only Codex takes one. Codex is an agent, and
//! what it reads here is a build log anyone who can push may have written, so
//! it gets nothing to act with: every tool is off, a command could read only
//! the system's own files, and its environment holds the token and no more.
//! `--strict-config` makes a Codex that has renamed one of these switches
//! refuse to start, rather than run with the tool on.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use oore_contract::runtime_update_preflight::SERVICE_PATH;
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use crate::ai_explain::{ProviderError, Reply};

pub(crate) const DEFAULT_MODEL: &str = "gpt-6.2-sol";

const CONFIG: &str = r#"model_instructions_file = "instructions.md"
approval_policy = "never"
web_search = "disabled"
project_doc_max_bytes = 0
default_permissions = "oore"

[permissions.oore.filesystem]
":minimal" = "read"

[skills]
include_instructions = false

[agents]
enabled = false

[features]
apps = false
browser_use = false
code_mode_host = false
computer_use = false
goals = false
hooks = false
image_generation = false
in_app_browser = false
memories = false
plugins = false
remote_plugin = false
shell_tool = false
skill_mcp_dependency_install = false
sleep_tool = false
tool_suggest = false
unified_exec = false
view_image = false
workspace_dependencies = false
"#;

/// What Codex needs from the daemon's own environment to reach OpenAI.
const PASSED_ON: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "CODEX_CA_CERTIFICATE",
];

/// Where Codex may be: beside Oore's data, where a container keeps it across
/// updates, in its installer's folder, or on the path. A service has a short
/// path of its own, so Homebrew's folders are always looked in.
fn search_path(data_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![data_dir.join("bin")];
    dirs.extend(dirs::home_dir().map(|home| home.join(".local/bin")));
    dirs.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    dirs.extend(std::env::split_paths(SERVICE_PATH));
    dirs
}

fn missing() -> ProviderError {
    ProviderError::new(
        "ai_codex_missing",
        "Codex is not installed on the computer that runs Oore",
    )
}

fn broken(what: &str, error: impl std::fmt::Display) -> ProviderError {
    ProviderError::new("ai_provider_error", format!("{what}: {error}"))
}

/// Codex says what went wrong in words only.
fn failure(said: &str) -> ProviderError {
    let lower = said.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| lower.contains(word));
    let code = if has(&["not logged in", "401", "403", "access token", "log in"]) {
        "ai_auth_failed"
    } else if has(&["usage limit", "rate limit", "429", "overloaded", "capacity"]) {
        "ai_rate_limited"
    } else {
        "ai_provider_error"
    };
    ProviderError::new(
        code,
        format!("Codex said: {}", said.chars().take(300).collect::<String>()),
    )
}

/// The answer in the events `codex exec --json` prints, one to a line.
fn read_events(stdout: &str, stderr: &str, model: &str) -> Result<Reply, ProviderError> {
    let mut text = None;
    let mut usage = None;
    let mut failed = None;
    for event in stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        match event["type"].as_str() {
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                text = event["item"]["text"].as_str().map(str::to_string);
            }
            Some("turn.completed") => usage = Some(event["usage"].clone()),
            Some("turn.failed") => {
                failed = event["error"]["message"].as_str().map(str::to_string);
            }
            _ => {}
        }
    }
    if let Some(said) = failed {
        return Err(failure(&said));
    }
    match (text, usage) {
        (Some(text), Some(usage)) => Ok(Reply {
            text,
            model: model.to_string(),
            input_tokens: usage["input_tokens"].as_i64(),
            output_tokens: usage["output_tokens"].as_i64(),
        }),
        _ => {
            let last = stderr.lines().rev().find(|line| !line.trim().is_empty());
            Err(failure(last.unwrap_or("nothing, and stopped").trim()))
        }
    }
}

pub(crate) async fn complete(
    token: &str,
    model: &str,
    system: &str,
    user: &str,
    schema: Option<&Value>,
    timeout: Duration,
) -> Result<Reply, ProviderError> {
    let data_dir = crate::util::resolve_oored_data_dir()
        .map_err(|e| broken("Could not find Oore's data folder", e))?;
    run(
        &search_path(&data_dir),
        token,
        model,
        system,
        user,
        schema,
        timeout,
    )
    .await
}

async fn run(
    path: &[PathBuf],
    token: &str,
    model: &str,
    system: &str,
    user: &str,
    schema: Option<&Value>,
    timeout: Duration,
) -> Result<Reply, ProviderError> {
    let codex = path
        .iter()
        .map(|dir| dir.join("codex"))
        .find(|file| file.is_file())
        .ok_or_else(missing)?;
    // A home of its own for each call: no login, settings or history of
    // whoever runs Oore is read, and nothing of the build stays behind.
    let home = tempfile::tempdir().map_err(|e| broken("Could not make a folder for Codex", e))?;
    let work = home.path().join("work");
    let schema_file = home.path().join("schema.json");
    let write = async {
        tokio::fs::create_dir(&work).await?;
        tokio::fs::write(home.path().join("config.toml"), CONFIG).await?;
        tokio::fs::write(home.path().join("instructions.md"), system).await?;
        if let Some(schema) = schema {
            tokio::fs::write(&schema_file, schema.to_string()).await?;
        }
        std::io::Result::Ok(())
    };
    write
        .await
        .map_err(|e| broken("Could not write Codex's settings", e))?;

    let mut command = tokio::process::Command::new(codex);
    command
        .args(["exec", "-", "--json", "--ephemeral", "--strict-config"])
        .args(["--skip-git-repo-check", "--model", model, "--cd"])
        .arg(&work)
        .env_clear()
        // The npm package is a script that looks for Node.
        .env("PATH", std::env::join_paths(path).unwrap_or_default())
        .env("HOME", home.path())
        .env("CODEX_HOME", home.path())
        .env("CODEX_ACCESS_TOKEN", token)
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for name in PASSED_ON {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    if schema.is_some() {
        command.arg("--output-schema").arg(&schema_file);
    }
    let mut child = command
        .spawn()
        .map_err(|e| broken("Could not start Codex", e))?;
    let stdin = child.stdin.take();
    let user = user.to_string();
    let answer = async {
        let feed = async {
            if let Some(mut stdin) = stdin {
                // One that stops early says why itself.
                let _ = stdin.write_all(user.as_bytes()).await;
            }
        };
        tokio::join!(feed, child.wait_with_output()).1
    };
    let output = tokio::time::timeout(timeout, answer)
        .await
        .map_err(|_| ProviderError::new("ai_timeout", "Codex did not answer in time"))?
        .map_err(|e| broken("Could not read Codex's answer", e))?;
    read_events(
        &String::from_utf8_lossy(&output.stdout),
        &String::from_utf8_lossy(&output.stderr),
        model,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Writes an executable script through a child process. Written from here,
    /// the file is open for writing in this process for a moment, and a test on
    /// another thread that starts a program in that moment hands the open file to
    /// it. Running the script then fails with "Text file busy".
    fn write_script(path: &std::path::Path, body: &str) {
        use std::io::Write as _;
        let mut writer = std::process::Command::new("/bin/sh")
            .args(["-c", "cat > \"$0\" && chmod 755 \"$0\""])
            .arg(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .expect("start a shell to write the script");
        let mut stdin = writer.stdin.take().expect("the shell's input");
        stdin
            .write_all(body.as_bytes())
            .expect("send the script to the shell");
        drop(stdin);
        assert!(writer.wait().expect("wait for the shell").success());
    }

    /// A `codex` that is this shell script.
    fn fake(script: &str) -> (tempfile::TempDir, Vec<PathBuf>) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("codex");
        write_script(&file, &format!("#!/bin/sh\n{script}"));
        let path = vec![dir.path().to_path_buf(), "/usr/bin".into(), "/bin".into()];
        (dir, path)
    }

    async fn ask(path: &[PathBuf], timeout: Duration) -> Result<Reply, ProviderError> {
        run(
            path,
            "at-secret",
            "gpt-6.2-sol",
            "Explain.",
            "the log",
            Some(&json!({ "type": "object" })),
            timeout,
        )
        .await
    }

    const LONG: Duration = Duration::from_secs(20);

    #[tokio::test]
    async fn gives_codex_the_log_the_token_and_no_tools() {
        let (dir, path) = fake(
            r#"out=$(dirname "$0")
cat > "$out/stdin"; env > "$out/env"; echo "$@" > "$out/args"
cp "$CODEX_HOME/config.toml" "$CODEX_HOME/instructions.md" "$CODEX_HOME/schema.json" "$out"
echo "$CODEX_HOME" > "$out/home"
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"type":"error","message":"a warning"}}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"{\"summary\":\"x\"}"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":20,"output_tokens":12}}'"#,
        );
        let reply = ask(&path, LONG).await.unwrap();
        assert_eq!(reply.text, r#"{"summary":"x"}"#);
        assert_eq!(reply.model, "gpt-6.2-sol");
        assert_eq!(
            (reply.input_tokens, reply.output_tokens),
            (Some(20), Some(12))
        );

        let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
        assert_eq!(read("stdin"), "the log");
        assert_eq!(read("instructions.md"), "Explain.");
        assert_eq!(read("schema.json"), r#"{"type":"object"}"#);
        assert!(read("args").contains("--strict-config"));
        assert!(!read("args").contains("at-secret"));
        assert!(read("env").contains("CODEX_ACCESS_TOKEN=at-secret"));
        // Cargo sets this for the test, as a service manager would its own.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        assert!(!read("env").contains("CARGO_MANIFEST_DIR"));
        for tool in ["shell_tool", "unified_exec", "code_mode_host", "plugins"] {
            assert!(read("config.toml").contains(&format!("{tool} = false")));
        }
        assert!(!Path::new(read("home").trim()).exists());
    }

    #[tokio::test]
    async fn says_what_kind_of_failure_it_was() {
        let cases = [
            (
                r#"echo '{"type":"turn.failed","error":{"message":"unexpected status 401 Unauthorized: nope"}}'; exit 1"#,
                "ai_auth_failed",
            ),
            (
                "echo 'Error: Not logged in. Run `codex login` or set CODEX_API_KEY.' >&2; exit 1",
                "ai_auth_failed",
            ),
            (
                r#"echo '{"type":"turn.failed","error":{"message":"You have hit your usage limit. Try again later."}}'; exit 1"#,
                "ai_rate_limited",
            ),
            (
                "echo 'unknown configuration field `features.shell_tool`' >&2; exit 1",
                "ai_provider_error",
            ),
        ];
        for (script, code) in cases {
            let (_dir, path) = fake(script);
            let error = ask(&path, LONG).await.err().unwrap();
            assert_eq!(error.code, code, "{}", error.detail);
        }
        let (_dir, path) = fake("sleep 30");
        let error = ask(&path, Duration::from_millis(200)).await.err().unwrap();
        assert_eq!(error.code, "ai_timeout");
        let empty = tempfile::tempdir().unwrap();
        let error = ask(&[empty.path().into()], LONG).await.err().unwrap();
        assert_eq!(error.code, "ai_codex_missing");
    }
}
