//! The promises `oore` makes scripts and agents, checked on the real binary:
//! exit codes, JSON errors on stderr, extra headers, and no prompt without a
//! terminal.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::sync::{OnceLock, mpsc};

fn oore(args: &[&str], envs: &[(&str, &str)]) -> Output {
    // On macOS, spawning a freshly linked unsigned binary from every test
    // thread simultaneously can contend inside syspolicyd/XProtect. One
    // synchronous warmup ensures the OS evaluates the binary once.
    static WARMED: OnceLock<()> = OnceLock::new();
    WARMED.get_or_init(|| {
        let _ = Command::new(env!("CARGO_BIN_EXE_oore"))
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    });

    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_oore"));
    command
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.path())
        .env("OORE_INSTALL_ROOT", home.path().join(".oore"))
        .env("OORE_CONFIG_FILE", home.path().join("config.json"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().unwrap()
}

fn stderr_json(output: &Output) -> serde_json::Value {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let line = stderr.lines().last().unwrap_or_default();
    serde_json::from_str(line).unwrap_or_else(|_| panic!("stderr is not JSON: {stderr}"))
}

/// Answers one request with `status` and `body`, and sends back the
/// request's head.
fn one_shot_server(status: &str, body: &str) -> (String, mpsc::Receiver<String>) {
    server(status, &[body])
}

/// Answers one request with each body in turn, and sends the head of each.
fn server(status: &str, bodies: &[&str]) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    let status = status.to_string();
    let bodies: Vec<String> = bodies.iter().map(ToString::to_string).collect();
    std::thread::spawn(move || {
        for body in bodies {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                head.push_str(&line);
            }
            let mut stream = stream;
            write!(
            stream,
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
            let _ = stream.flush();
            let _ = reader.read(&mut [0; 1]);
            sender.send(head).unwrap();
        }
    });
    (url, receiver)
}

#[test]
fn a_damaged_config_file_says_how_to_repair_it() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("cli.json");
    std::fs::write(&config, "{\"daemon_url\": \"http").unwrap();
    let output = oore(
        &["logout"],
        &[("OORE_CONFIG_FILE", &config.display().to_string())],
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr).replace('\n', " ");
    assert!(stderr.contains("Delete that file"), "{stderr}");
    assert!(stderr.contains("oore login"), "{stderr}");
    std::fs::remove_file(&config).unwrap();
    let output = oore(
        &["logout"],
        &[("OORE_CONFIG_FILE", &config.display().to_string())],
    );
    assert!(output.status.success());
}

#[test]
fn a_usage_error_exits_64_and_is_json_with_json() {
    let output = oore(&["build", "lsit", "--json"], &[]);
    assert_eq!(output.status.code(), Some(64));
    assert!(output.stdout.is_empty());
    let error = stderr_json(&output);
    assert_eq!(error["code"], "usage");
    assert_eq!(error["exit_code"], 64);

    let output = oore(&["build", "lsit"], &[]);
    assert_eq!(output.status.code(), Some(64));
}

#[test]
fn help_still_exits_0() {
    let output = oore(&["--help"], &[]);
    assert_eq!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stdout).contains("Exit codes:"));
}

#[test]
fn not_signed_in_exits_4() {
    let output = oore(&["build", "list", "--json"], &[]);
    assert_eq!(output.status.code(), Some(4));
    let error = stderr_json(&output);
    assert_eq!(error["code"], "not_signed_in");
    assert!(error["hint"].as_str().unwrap().contains("OORE_TOKEN"));
}

#[test]
fn an_api_404_exits_5_with_the_api_code_and_sends_the_extra_headers() {
    let (url, head) = one_shot_server(
        "404 Not Found",
        r#"{"error":"Build not found","code":"build_not_found"}"#,
    );
    let output = oore(
        &[
            "build",
            "show",
            "b_missing",
            "--json",
            "--header",
            "X-Flag: two",
        ],
        &[
            ("OORE_URL", &url),
            ("OORE_TOKEN", "oore_test"),
            ("OORE_HTTP_HEADERS", "CF-Access-Client-Id: abc\nX-Flag: one"),
        ],
    );
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    assert!(output.stdout.is_empty());
    let error = stderr_json(&output);
    assert_eq!(error["code"], "build_not_found");
    assert_eq!(error["status"], 404);

    let head = head.recv().unwrap().to_ascii_lowercase();
    assert!(head.starts_with("get /v1/builds/b_missing "), "{head}");
    assert!(head.contains("authorization: bearer oore_test"));
    assert!(head.contains("cf-access-client-id: abc"));
    // --header wins over the environment.
    assert!(head.contains("x-flag: two"));
    assert!(!head.contains("x-flag: one"));
}

#[test]
fn the_old_variable_names_still_work() {
    let (url, head) = one_shot_server("403 Forbidden", r#"{"error":"No","code":"forbidden"}"#);
    let output = oore(
        &["build", "show", "b1"],
        &[("OORE_DAEMON_URL", &url), ("OORE_SESSION_TOKEN", "old")],
    );
    assert_eq!(output.status.code(), Some(4));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Error: build lookup failed (HTTP 403)")
    );
    assert!(
        head.recv()
            .unwrap()
            .to_ascii_lowercase()
            .contains("bearer old")
    );
}

// Elsewhere only the CLI installs, so there is no profile to ask for.
#[cfg(target_os = "macos")]
#[test]
fn install_without_a_terminal_names_the_flag() {
    let output = oore(&["install"], &[]);
    assert_ne!(output.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--profile"));
}

#[test]
fn restore_without_a_terminal_needs_yes() {
    let output = oore(
        &[
            "backup",
            "restore",
            "--input",
            "/nonexistent.tar.gz",
            "--json",
        ],
        &[],
    );
    assert_eq!(output.status.code(), Some(64));
    let error = stderr_json(&output);
    assert!(error["error"].as_str().unwrap().contains("--yes"));
}

/// Runs `oore` on a terminal and types `answer` once it shows `question`.
/// Gives the exit code and all the terminal showed.
fn oore_on_a_terminal(
    args: &[&str],
    envs: &[(&str, &str)],
    question: &str,
    answer: &str,
) -> (Option<i32>, String) {
    use std::os::fd::{FromRawFd, OwnedFd};

    let (mut ours, mut theirs) = (-1, -1);
    // SAFETY: Both out-pointers are live, and the name, settings and size may
    // be null.
    let opened = unsafe {
        libc::openpty(
            &mut ours,
            &mut theirs,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "{}", std::io::Error::last_os_error());
    // SAFETY: `openpty` returned two new descriptors that nothing else owns.
    let (ours, theirs) = unsafe { (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs)) };

    let home = tempfile::tempdir().unwrap();
    // The command holds our copies of the program's side. They go with it, so
    // reading ends when the program does.
    let mut child = Command::new(env!("CARGO_BIN_EXE_oore"))
        .args(args)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("TERM", "xterm")
        .env("HOME", home.path())
        .env("OORE_INSTALL_ROOT", home.path().join(".oore"))
        .env("OORE_CONFIG_FILE", home.path().join("config.json"))
        .envs(envs.iter().copied())
        .stdin(theirs.try_clone().unwrap())
        .stdout(theirs.try_clone().unwrap())
        .stderr(theirs)
        .spawn()
        .unwrap();
    let mut terminal = std::fs::File::from(ours);
    let mut shown = Vec::new();
    let mut answered = false;
    let mut chunk = [0; 1024];
    // Linux ends a closed terminal with an error, macOS with nothing to read.
    while let Ok(read @ 1..) = terminal.read(&mut chunk) {
        shown.extend_from_slice(&chunk[..read]);
        if !answered && String::from_utf8_lossy(&shown).contains(question) {
            terminal.write_all(answer.as_bytes()).unwrap();
            answered = true;
        }
    }
    let status = child.wait().unwrap();
    (status.code(), String::from_utf8_lossy(&shown).into_owned())
}

#[test]
fn restore_on_a_terminal_asks_before_it_replaces_the_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).display().to_string();
    let (database, key, backup) = (path("oore.db"), path("encryption.key"), path("b.tar.gz"));
    std::fs::write(&database, b"").unwrap();
    std::fs::write(&key, [7u8; 32]).unwrap();
    let files = ["--state-file", &database, "--key-file", &key];
    let created = oore(
        &[&["backup", "create", "--output", &backup], &files[..]].concat(),
        &[],
    );
    assert!(created.status.success(), "{created:?}");
    // The state now has a key that the backup does not.
    std::fs::write(&key, [8u8; 32]).unwrap();

    for (answer, code, key_after) in [("n", 1, 8u8), ("y", 0, 7u8)] {
        // Restore first makes sure that no daemon runs.
        let (url, _request) = one_shot_server("503 Service Unavailable", "");
        let (exit, shown) = oore_on_a_terminal(
            &[&["backup", "restore", "--input", &backup], &files[..]].concat(),
            &[("OORE_URL", &url)],
            "Replace the Oore state",
            answer,
        );
        assert_eq!(exit, Some(code), "{answer}: {shown}");
        assert_eq!(
            std::fs::read(&key).unwrap(),
            [key_after; 32],
            "{answer}: {shown}"
        );
    }
}

#[test]
fn the_command_tree_is_json() {
    let output = oore(&["commands", "--json"], &[]);
    assert_eq!(output.status.code(), Some(0));
    let tree: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(tree["exit_codes"]["64"], "usage error");
    let build = tree["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|command| command["name"] == "build")
        .unwrap();
    let names: Vec<&str> = build["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    for wanted in [
        "run", "watch", "list", "show", "logs", "why", "cancel", "rerun",
    ] {
        assert!(names.contains(&wanted), "{wanted} missing from {names:?}");
    }
}

#[test]
fn version_is_json_with_json() {
    let output = oore(&["version", "--json"], &[]);
    assert_eq!(output.status.code(), Some(0));
    let version: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(version["binary"], env!("CARGO_PKG_VERSION"));
}

#[test]
fn config_and_pipeline_file_commands_print_the_json_they_promise() {
    let json = |args: &[&str]| -> serde_json::Value {
        let output = oore(args, &[]);
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{args:?} printed no JSON: {output:?}"))
    };
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(".oore.yaml");
    std::fs::write(&file, "version: 1\nplatforms: [android]\n").unwrap();
    let path = file.to_str().unwrap();

    let saved = json(&[
        "config",
        "set",
        "daemon_url",
        "http://127.0.0.1:1",
        "--json",
    ]);
    assert_eq!(saved["key"], "daemon_url");

    let valid = json(&["pipeline", "validate", path, "--json"]);
    assert_eq!(valid["valid"], true);
    assert_eq!(valid["path"], path);

    let printed = json(&["pipeline", "migrate", path, "--json"]);
    assert_eq!(printed["migrated"], true);
    assert_eq!(printed["written_to"], serde_json::Value::Null);
    let written = json(&["pipeline", "migrate", path, "--write", "--json"]);
    assert_eq!(written["written_to"], path);
    assert_eq!(
        written["yaml"].as_str().unwrap(),
        std::fs::read_to_string(&file).unwrap()
    );
    assert_eq!(
        json(&["pipeline", "migrate", path, "--json"])["migrated"],
        false
    );
}

#[test]
fn a_backup_succeeds_after_one_that_was_stopped_midway() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).display().to_string();
    let (database, key, output) = (path("oore.db"), path("encryption.key"), path("b.tar.gz"));
    std::fs::write(&database, b"").unwrap();
    std::fs::write(&key, [7u8; 32]).unwrap();
    // What a killed attempt leaves behind.
    std::fs::write(path(".b.tar.gz.tmp"), b"half an archive").unwrap();

    let created = oore(
        &[
            "backup",
            "create",
            "--output",
            &output,
            "--state-file",
            &database,
            "--key-file",
            &key,
        ],
        &[],
    );
    assert!(created.status.success(), "{created:?}");
    assert!(std::path::Path::new(&output).is_file());
    assert!(!std::path::Path::new(&path(".b.tar.gz.tmp")).exists());
}

#[test]
fn a_backup_to_a_bare_file_name_lands_in_the_current_directory() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("oore.db"), b"").unwrap();
    std::fs::write(dir.path().join("encryption.key"), [7u8; 32]).unwrap();

    let created = Command::new(env!("CARGO_BIN_EXE_oore"))
        .args(["backup", "create", "--output", "b.tar.gz"])
        .args(["--state-file", "oore.db", "--key-file", "encryption.key"])
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", dir.path())
        .env("OORE_INSTALL_ROOT", dir.path().join(".oore"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(created.status.success(), "{created:?}");
    assert!(dir.path().join("b.tar.gz").is_file());
}

#[test]
fn notes_draft_reads_the_draft_route() {
    let app = r#"{"project":{"id":"p1","name":"Kite","settings":{},"created_by":"u1",
        "created_at":0,"updated_at":0,"current_user_role":"developer"},
        "pipeline_count":1,"build_count":0,"current_user_role":"developer"}"#;
    let (url, head) = server("200 OK", &[app, r#"{"text":"- Faster sync"}"#]);
    let output = oore(
        &["notes", "draft", "--app", "p1", "--version", "2.5.1"],
        &[("OORE_URL", &url), ("OORE_TOKEN", "oore_test")],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"- Faster sync\n");
    let lookup = head.recv().unwrap();
    assert!(lookup.starts_with("GET /v1/projects/p1 "), "{lookup}");
    let head = head.recv().unwrap();
    // The daemon answers this path to GET only.
    assert!(
        head.starts_with("GET /v1/projects/p1/release-notes/2.5.1/draft "),
        "{head}"
    );
}

#[test]
fn a_rejected_login_token_exits_4() {
    let (url, _request) = one_shot_server(
        "401 Unauthorized",
        r#"{"error":"Session is invalid","code":"unauthorized"}"#,
    );
    let output = oore(
        &["login", "--token", "bad", "--daemon-url", &url, "--json"],
        &[],
    );
    assert_eq!(output.status.code(), Some(4), "{output:?}");
    assert_eq!(stderr_json(&output)["code"], "unauthorized");
}

#[test]
fn a_user_is_named_by_email_not_by_the_name_another_person_chose() {
    let mallory = r#"{"id":"u1","email":"mallory@example.com","display_name":"dana@example.com","role":"developer","status":"active","created_at":1,"updated_at":1}"#;
    // A service account is not found by a name that looks like an email.
    let bot = r#"{"id":"u3","email":"service-account+u3@oore.invalid","display_name":"dana@example.com","kind":"service","role":"developer","status":"active","created_at":1,"updated_at":1}"#;
    let dana = r#"{"id":"u2","email":"dana@example.com","role":"qa_viewer","status":"active","created_at":1,"updated_at":1}"#;
    let (url, heads) = server(
        "200 OK",
        &[
            &format!(r#"{{"users":[{bot},{mallory},{dana}],"total":3}}"#),
            &format!(r#"{{"user":{dana}}}"#),
        ],
    );
    let output = oore(
        &["user", "set-role", "Dana@example.com", "developer"],
        &[("OORE_URL", &url), ("OORE_TOKEN", "oore_test")],
    );
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    heads.recv().unwrap();
    let change = heads.recv().unwrap();
    assert!(change.starts_with("PATCH /v1/users/u2/role "), "{change}");
}

#[test]
fn approving_needs_a_person_at_a_terminal() {
    for args in [
        ["approval", "approve", "a1", "--json"],
        ["build", "approve", "12", "--json"],
    ] {
        let output = oore(&args, &[("OORE_URL", "http://127.0.0.1:9")]);
        assert_eq!(output.status.code(), Some(64), "{output:?}");
        let error = stderr_json(&output)["error"].to_string();
        assert!(error.contains("a person approves this"), "{error}");
    }
    let yes = oore(&["approval", "approve", "a1", "--yes"], &[]);
    assert_eq!(yes.status.code(), Some(64), "{yes:?}");
}

#[test]
fn a_held_build_is_rejected_with_its_reason() {
    let build = |status: &str, approval: &str| {
        format!(
            r#"{{"build":{{"id":"b1","project_id":"p1","pipeline_id":"pl1","build_number":12,
            "status":"{status}","trigger_type":"manual","config_snapshot":{{}},"queued_at":0,
            "created_at":0,"updated_at":0,"approval":{{"state":"{approval}","requested_at":0}}}},
            "events":[]}}"#
        )
    };
    let held = build("queued", "pending");
    let args = ["build", "reject", "b1", "--yes", "--reason", "Wrong branch"];
    let (url, heads) = server("200 OK", &[&held, &build("canceled", "rejected")]);
    let envs = [("OORE_URL", url.as_str()), ("OORE_TOKEN", "t")];
    let output = oore(&args, &envs);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"Build #12 canceled\n");
    let asked = String::from_utf8_lossy(&output.stderr);
    assert!(asked.contains("waiting for approval"), "{asked}");
    heads.recv().unwrap();
    let sent = heads.recv().unwrap();
    assert!(sent.starts_with("POST /v1/builds/b1/reject "), "{sent}");

    let (url, _heads) = one_shot_server("200 OK", &build("running", "approved"));
    let envs = [("OORE_URL", url.as_str()), ("OORE_TOKEN", "t")];
    let output = oore(&["build", "reject", "b1", "--yes", "--json"], &envs);
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert_eq!(stderr_json(&output)["code"], "not_awaiting_approval");
}

#[test]
fn deleting_finds_the_runner_by_name_and_needs_a_yes() {
    let runners = r#"{"runners":[
        {"id":"r1","name":"Mac 1","status":"offline","capabilities":{},"created_at":0,"updated_at":0},
        {"id":"r2","name":"Mac 2","status":"offline","capabilities":{},"created_at":0,"updated_at":0}],
        "total":2,"online_total":0}"#;
    let (url, _heads) = server("200 OK", &[runners]);
    let envs = [("OORE_URL", url.as_str()), ("OORE_TOKEN", "t")];
    let output = oore(&["runner", "delete", "mac 2"], &envs);
    assert_eq!(output.status.code(), Some(64), "{output:?}");

    let (url, heads) = server("200 OK", &[runners, "{}"]);
    let envs = [("OORE_URL", url.as_str()), ("OORE_TOKEN", "t")];
    let output = oore(&["runner", "delete", "mac 2", "--yes"], &envs);
    assert_eq!(output.stdout, b"Removed runner Mac 2.\n", "{output:?}");
    heads.recv().unwrap();
    let sent = heads.recv().unwrap();
    assert!(sent.starts_with("DELETE /v1/runners/r2 "), "{sent}");
}

#[test]
fn an_empty_or_missing_value_is_a_usage_error() {
    let envs = [("OORE_URL", "http://127.0.0.1:9"), ("OORE_TOKEN", "t")];
    for args in [
        &["notes", "set", "--app", "Kite", "--version", "1.0.0"][..],
        &["secret", "set", "KEY", "--app", "Kite"],
        &["token", "create", "--name", " "],
        &["tester", "group", "create", "--name", ""],
        &["app", "update", "Kite"],
        &["pipeline", "update", "Kite/Release", "--name", " "],
        &[
            "pipeline",
            "update",
            "Kite/Release",
            "--enable",
            "--disable",
        ],
    ] {
        let output = oore(args, &envs);
        assert_eq!(output.status.code(), Some(64), "{args:?} {output:?}");
    }
}

#[test]
fn a_missing_pipeline_file_says_how_to_write_one() {
    let output = oore(
        &["pipeline", "validate", "nowhere/.oore.yaml", "--json"],
        &[],
    );
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let error = stderr_json(&output);
    assert_eq!(error["code"], "pipeline_file_not_found");
    assert!(error["hint"].as_str().unwrap().contains("`oore init`"));
}

/// The new token is shown once, so nothing is made when nobody can see it.
#[test]
#[cfg(unix)]
fn a_token_is_not_rotated_into_nowhere() {
    let status = Command::new(env!("CARGO_BIN_EXE_oore"))
        .args(["token", "rotate", "t1", "--yes"])
        .env("OORE_URL", "http://127.0.0.1:9")
        .env("OORE_TOKEN", "t")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(64));
}
