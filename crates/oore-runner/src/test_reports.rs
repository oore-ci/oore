//! Test results from build steps.
//!
//! A `flutter test` or `dart test` step gets `--file-reporter json:<file>` so
//! the log keeps the readable output while the machine-readable event stream
//! lands in the per-build reports directory. Steps can also write JUnit XML
//! files to `$OORE_TEST_REPORTS_DIR`. After each step the runner parses and
//! removes every report in that directory.
//!
//! Two more tools need no setup. A `npm test` step that runs Jest or Vitest
//! gets their JSON reporter, and the JUnit files Gradle keeps in every
//! module's `build` folder are read where they are.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use oore_contract::{RunnerTestFailure, RunnerTestReport};
use sha2::{Digest, Sha256};

pub(crate) const TEST_REPORTS_DIR_ENV: &str = "OORE_TEST_REPORTS_DIR";
/// Reports directory, relative to the build workspace.
pub(crate) const TEST_REPORTS_SUBDIR: &str = ".oore/test-reports";

/// Failures sent per report; totals still count every failure.
const MAX_FAILURES_PER_REPORT: usize = 200;
const MAX_MESSAGE_BYTES: usize = 2048;
const MAX_STACK_TRACE_BYTES: usize = 4096;
pub(crate) const MAX_REPORT_FILE_BYTES: u64 = 64 * 1024 * 1024;

const TEST_COMMANDS: [&[&str]; 4] = [
    &["flutter", "test"],
    &["fvm", "flutter", "test"],
    &["dart", "test"],
    &["fvm", "dart", "test"],
];

/// The folder a command goes to first and the rest of it: Oore's own steps for
/// an app below the top of its repository are `cd apps/shop && flutter test`.
fn after_folder(command: &str) -> (Option<&str>, &str) {
    command
        .trim_start()
        .strip_prefix("cd ")
        .and_then(|rest| rest.split_once(" && "))
        .map(|(folder, rest)| (folder.trim().trim_matches(['\'', '"']), rest))
        .filter(|(folder, _)| {
            !folder
                .chars()
                .any(|c| c.is_whitespace() || "$`\\;|&<>()*?~'\"".contains(c))
        })
        .map_or((None, command), |(folder, rest)| (Some(folder), rest))
}

/// Add the reporter `add` picks to the command that follows a `cd`.
fn in_its_folder(command: &str, add: impl FnOnce(Option<&str>, &str) -> String) -> String {
    let (folder, rest) = after_folder(command);
    let start = &command[..command.len() - rest.len()];
    format!("{start}{}", add(folder, rest))
}

/// Add a JSON file reporter to a plain `flutter test` or `dart test` command.
/// Compound shell commands and commands that already pick a file reporter
/// are left alone; they can write reports to `$OORE_TEST_REPORTS_DIR`.
pub(crate) fn with_test_file_reporter(command: &str, report_path: &Path) -> String {
    in_its_folder(command, |_, command| {
        with_dart_reporter(command, report_path)
    })
}

fn with_dart_reporter(command: &str, report_path: &Path) -> String {
    let is_compound = SHELL_SYNTAX.iter().any(|token| command.contains(token));
    let args: Vec<&str> = command.split_whitespace().collect();
    let is_test = TEST_COMMANDS.iter().any(|prefix| args.starts_with(prefix));
    let has_file_reporter = args.iter().any(|arg| arg.starts_with("--file-reporter"));
    if is_compound || !is_test || has_file_reporter {
        return command.to_string();
    }
    let reporter = format!("--file-reporter=json:{}", report_path.display());
    format!(
        "{} {}",
        command.trim_end(),
        crate::tart::shell_quote(&reporter)
    )
}

const SHELL_SYNTAX: [&str; 11] = ["&&", "||", ";", "|", ">", "<", "`", "$(", "\n", "&", "#"];

/// Add the JSON reporter to a plain command that runs Jest or Vitest, itself
/// or through a script of the `package.json` where it runs. Both print what
/// they always print. Anything less certain is left alone.
pub(crate) fn with_script_test_reporter(
    command: &str,
    workspace: &Path,
    report_path: &Path,
) -> String {
    in_its_folder(command, |folder, command| {
        let folder =
            folder.map_or_else(|| workspace.to_path_buf(), |folder| workspace.join(folder));
        with_javascript_reporter(command, &folder, report_path)
    })
}

fn with_javascript_reporter(command: &str, workspace: &Path, report_path: &Path) -> String {
    let unchanged = || command.to_string();
    let args: Vec<&str> = command.split_whitespace().collect();
    // The script a package manager runs, and whether npm needs `--` before
    // the script's own options.
    let (script, separator) = match args.as_slice() {
        ["npm", "test" | "t", ..] => (Some("test"), true),
        ["npm", "run", script, ..] => (Some(*script), true),
        ["yarn" | "pnpm", "run", script, ..] => (Some(*script), false),
        ["npx", ..] | ["pnpm", "exec", ..] => (None, false),
        ["yarn" | "pnpm", script, ..] => (Some(*script), false),
        _ => return unchanged(),
    };
    let script_body = script.and_then(|script| package_script(workspace, script));
    let tool_command = match (&script_body, args.as_slice()) {
        (Some(body), _) => body.as_str(),
        (None, ["npx", ..]) => command.trim_start().trim_start_matches("npx"),
        (None, ["pnpm", "exec", ..]) => command.split_once("exec").map_or("", |(_, rest)| rest),
        // `yarn jest` runs the package's program when no script has the name.
        (None, ["yarn" | "pnpm", "jest" | "vitest", ..]) => command
            .split_once(char::is_whitespace)
            .map_or("", |(_, rest)| rest),
        _ => return unchanged(),
    };
    let has_shell_syntax = |text: &str| SHELL_SYNTAX.iter().any(|token| text.contains(token));
    if has_shell_syntax(command) || has_shell_syntax(tool_command) {
        return unchanged();
    }
    let picks_a_report = |text: &str| {
        text.split_whitespace().any(|arg| {
            arg.starts_with("--json")
                || arg.starts_with("--outputFile")
                || arg.starts_with("--reporter")
        })
    };
    if picks_a_report(command) || picks_a_report(tool_command) {
        return unchanged();
    }
    let tool = tool_command
        .split_whitespace()
        .find(|word| !is_env_assignment(word) && *word != "cross-env");
    let file =
        |option: &str| crate::tart::shell_quote(&format!("{option}={}", report_path.display()));
    let options = match tool {
        Some("jest") => format!("--json {}", file("--outputFile")),
        Some("vitest") => format!(
            "--reporter=default --reporter=json {}",
            file("--outputFile.json")
        ),
        _ => return unchanged(),
    };
    let separator = if separator && !args.contains(&"--") {
        "-- "
    } else {
        ""
    };
    format!("{} {separator}{options}", command.trim_end())
}

fn is_env_assignment(word: &str) -> bool {
    word.split_once('=')
        .is_some_and(|(key, _)| oore_contract::is_valid_pipeline_env_key(key))
}

fn package_script(workspace: &Path, name: &str) -> Option<String> {
    let path = workspace.join("package.json");
    if !std::fs::symlink_metadata(&path).ok()?.is_file() {
        return None;
    }
    let package: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    Some(package["scripts"][name].as_str()?.to_string())
}

/// The JUnit files Gradle and the Android plugin write by themselves: unit
/// tests in `build/test-results` and device tests in
/// `build/outputs/androidTest-results`.
pub(crate) fn gradle_reports(workspace: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, inside_results: bool, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let (path, name) = (entry.path(), entry.file_name());
            let Some(name) = name.to_str() else { continue };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_file() {
                if inside_results && name.starts_with("TEST-") && name.ends_with(".xml") {
                    found.push(path);
                }
            } else if kind.is_dir() && inside_results {
                walk(&path, true, found);
            } else if kind.is_dir() && name == "build" {
                // Flutter gives every module a folder in one shared `build`.
                let modules = std::fs::read_dir(&path).into_iter().flatten().flatten();
                let modules = modules
                    .filter(|module| module.file_type().is_ok_and(|kind| kind.is_dir()))
                    .map(|module| module.path());
                for output in std::iter::once(path.clone()).chain(modules) {
                    for results in ["test-results", "outputs/androidTest-results"] {
                        let results = output.join(results);
                        if !is_linked_dir(&results) {
                            walk(&results, true, found);
                        }
                    }
                }
            } else if kind.is_dir()
                && !name.starts_with('.')
                && !["node_modules", "Pods"].contains(&name)
            {
                walk(&path, false, found);
            }
        }
    }
    let mut found = Vec::new();
    walk(workspace, false, &mut found);
    found.sort();
    found
}

/// Reports the build already sent. Gradle leaves its files in place, so a
/// later step finds them again.
#[derive(Default)]
pub(crate) struct SentReports(HashSet<[u8; 32]>);

/// Whether `dir` or its parent is a link. The build controls both, and through
/// a link the runner would read, write or remove files outside the workspace.
pub(crate) fn is_linked_dir(dir: &Path) -> bool {
    dir.is_symlink() || dir.parent().is_some_and(Path::is_symlink)
}

/// Parse and remove every report in `dir`. A step that wrote none there gets
/// the ones `gradle` lists, which stay. Reports in `sent` are left out.
/// Returns `None` when the step wrote no reports, and the names of the files
/// that were none. Paths under any of `workspaces` (the host workspace and,
/// for a VM build, its guest path) are made relative. Failure text goes
/// through `mask` before it is cut to size, so a secret that straddles the
/// cut is still masked whole.
pub(crate) fn collect_test_reports(
    dir: &Path,
    workspaces: &[PathBuf],
    step: &str,
    gradle: &[PathBuf],
    sent: &mut SentReports,
    mask: impl Fn(&str) -> String,
) -> (Option<RunnerTestReport>, Vec<String>) {
    if is_linked_dir(dir) {
        return (None, Vec::new());
    }
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.is_file())
        .collect();
    files.sort();

    let prefixes: Vec<String> = workspaces
        .iter()
        .flat_map(|workspace| workspace_prefixes(workspace))
        .collect();
    let mut report = RunnerTestReport {
        step: step.to_string(),
        ..Default::default()
    };
    let mut found = false;
    let mut unreadable = Vec::new();
    let mut read = HashSet::new();
    let reported_itself = !files.is_empty();
    for file in files.iter().chain(gradle) {
        let raw = std::fs::symlink_metadata(file)
            .ok()
            .filter(|meta| meta.is_file() && meta.len() <= MAX_REPORT_FILE_BYTES)
            .and_then(|_| std::fs::read_to_string(file).ok());
        let from_gradle = file.parent() != Some(dir);
        if !from_gradle {
            let _ = std::fs::remove_file(file);
        }
        if let Some(raw) = &raw {
            let digest: [u8; 32] = Sha256::digest(raw).into();
            read.insert(digest);
            if sent.0.contains(&digest) {
                continue;
            }
        }
        // The step already picked what to report.
        if from_gradle && reported_itself {
            continue;
        }
        let parsed = raw.and_then(|raw| match file.extension().and_then(|ext| ext.to_str()) {
            Some("json") => parse_dart_json_report(&raw).or_else(|| parse_jest_report(&raw)),
            Some("xml") => parse_junit_report(&raw),
            _ => None,
        });
        let Some(parsed) = parsed else {
            unreadable.extend(file.file_name().map(|name| name.display().to_string()));
            continue;
        };
        found = true;
        report.total += parsed.total;
        report.passed += parsed.passed;
        report.failed += parsed.failed;
        report.skipped += parsed.skipped;
        report.duration_ms += parsed.duration_ms;
        report.failures.extend(parsed.failures);
    }
    sent.0.extend(read);
    if !found {
        return (None, unreadable);
    }
    report.failures.truncate(MAX_FAILURES_PER_REPORT);
    for failure in &mut report.failures {
        failure.suite = mask(&strip_prefixes(&failure.suite, &prefixes));
        failure.name = mask(&strip_prefixes(&failure.name, &prefixes));
        failure.message = failure.message.take().map(|message| {
            truncate(
                &mask(&strip_prefixes(&message, &prefixes)),
                MAX_MESSAGE_BYTES,
            )
        });
        failure.stack_trace = failure.stack_trace.take().map(|stack| {
            truncate(
                &mask(&strip_prefixes(&stack, &prefixes)),
                MAX_STACK_TRACE_BYTES,
            )
        });
    }
    (Some(report), unreadable)
}

pub(crate) fn summary_line(report: &RunnerTestReport) -> String {
    format!(
        "[oore-tests] {} tests: {} passed, {} failed, {} skipped",
        report.total, report.passed, report.failed, report.skipped
    )
}

/// macOS temp paths often appear both as `/var/...` and `/private/var/...`.
pub(crate) fn workspace_prefixes(workspace: &Path) -> Vec<String> {
    let mut prefixes = vec![format!("{}/", workspace.display())];
    if let Ok(canonical) = workspace.canonicalize() {
        let canonical = format!("{}/", canonical.display());
        if !prefixes.contains(&canonical) {
            prefixes.push(canonical);
        }
    }
    prefixes
}

pub(crate) fn strip_prefixes(value: &str, prefixes: &[String]) -> String {
    let mut value = value.to_string();
    for prefix in prefixes {
        value = value.replace(prefix.as_str(), "");
    }
    value
}

pub(crate) fn truncate(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let end = value.floor_char_boundary(max_bytes);
    format!("{}…", &value[..end])
}

fn join_nonempty(parts: &[String]) -> Option<String> {
    let parts: Vec<&str> = parts
        .iter()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Parse the `dart test` JSON reporter protocol, which `flutter test
/// --machine` and `--file-reporter json:` both emit: one event per line.
/// Returns `None` for JSON that is not a test event stream.
pub(crate) fn parse_dart_json_report(raw: &str) -> Option<RunnerTestReport> {
    struct TestStart {
        name: String,
        suite_id: i64,
        started_ms: i64,
    }
    let mut suites: HashMap<i64, String> = HashMap::new();
    let mut tests: HashMap<i64, TestStart> = HashMap::new();
    let mut errors: HashMap<i64, (Vec<String>, Vec<String>)> = HashMap::new();
    let mut report = RunnerTestReport::default();
    let mut last_time = 0;
    let mut is_test_stream = false;

    for line in raw.lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        let time = event.get("time").and_then(|t| t.as_i64()).unwrap_or(0);
        last_time = last_time.max(time);
        match event.get("type").and_then(|t| t.as_str()) {
            Some("start") => is_test_stream = true,
            Some("suite") => {
                let suite = &event["suite"];
                if let (Some(id), Some(path)) = (suite["id"].as_i64(), suite["path"].as_str()) {
                    suites.insert(id, path.to_string());
                }
            }
            Some("testStart") => {
                let test = &event["test"];
                if let Some(id) = test["id"].as_i64() {
                    tests.insert(
                        id,
                        TestStart {
                            name: test["name"].as_str().unwrap_or_default().to_string(),
                            suite_id: test["suiteID"].as_i64().unwrap_or(-1),
                            started_ms: time,
                        },
                    );
                }
            }
            Some("error") => {
                if let Some(id) = event["testID"].as_i64() {
                    let entry = errors.entry(id).or_default();
                    entry
                        .0
                        .push(event["error"].as_str().unwrap_or_default().to_string());
                    entry
                        .1
                        .push(event["stackTrace"].as_str().unwrap_or_default().to_string());
                }
            }
            Some("testDone") => {
                let Some(id) = event["testID"].as_i64() else {
                    continue;
                };
                let result = event["result"].as_str().unwrap_or("success");
                // Hidden tests are synthetic, such as suite loading; they only
                // matter when they fail.
                if event["hidden"].as_bool().unwrap_or(false) && result == "success" {
                    continue;
                }
                report.total += 1;
                if event["skipped"].as_bool().unwrap_or(false) {
                    report.skipped += 1;
                } else if result == "success" {
                    report.passed += 1;
                } else {
                    report.failed += 1;
                    let test = tests.get(&id);
                    let (messages, stacks) = errors.remove(&id).unwrap_or_default();
                    report.failures.push(RunnerTestFailure {
                        suite: test
                            .and_then(|test| suites.get(&test.suite_id))
                            .cloned()
                            .unwrap_or_default(),
                        name: test.map_or_default(|test| test.name.clone()),
                        message: join_nonempty(&messages),
                        stack_trace: join_nonempty(&stacks),
                        duration_ms: test.map(|test| (time - test.started_ms).max(0)),
                    });
                }
            }
            _ => {}
        }
    }
    report.duration_ms = last_time;
    is_test_stream.then_some(report)
}

/// Parse the JSON report of Jest, which Vitest writes too. Returns `None` for
/// any other JSON.
fn parse_jest_report(raw: &str) -> Option<RunnerTestReport> {
    let json: serde_json::Value = serde_json::from_str(raw).ok()?;
    json.get("numTotalTests")?;
    let millis = |value: &serde_json::Value| value.as_f64().map(|value| value.round() as i64);
    let mut report = RunnerTestReport::default();
    let (mut started, mut ended) = (i64::MAX, 0);
    for file in json["testResults"].as_array()? {
        let suite = file["name"].as_str().unwrap_or_default();
        started = started.min(millis(&file["startTime"]).unwrap_or(i64::MAX));
        ended = ended.max(millis(&file["endTime"]).unwrap_or(0));
        let tests = file["assertionResults"].as_array();
        for test in tests.into_iter().flatten() {
            report.total += 1;
            match test["status"].as_str() {
                Some("passed") => report.passed += 1,
                Some("failed") => {
                    report.failed += 1;
                    let messages: Vec<String> = test["failureMessages"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|message| message.as_str().map(without_colors))
                        .collect();
                    let (message, stack_trace) = split_stack(&messages.join("\n\n"));
                    report.failures.push(RunnerTestFailure {
                        suite: suite.to_string(),
                        name: test["fullName"].as_str().unwrap_or_default().to_string(),
                        message,
                        stack_trace,
                        duration_ms: millis(&test["duration"]),
                    });
                }
                // Skipped, pending, todo and disabled tests did not run.
                _ => report.skipped += 1,
            }
        }
        // A file that does not load has no tests, only a message.
        if tests.is_none_or(Vec::is_empty) && file["status"].as_str() == Some("failed") {
            report.total += 1;
            report.failed += 1;
            let text = without_colors(file["message"].as_str().unwrap_or_default());
            let (message, stack_trace) = split_stack(&text);
            report.failures.push(RunnerTestFailure {
                suite: suite.to_string(),
                name: "The file could not be loaded".to_string(),
                message,
                stack_trace,
                duration_ms: None,
            });
        }
    }
    report.duration_ms = (ended - started.min(ended)).max(0);
    Some(report)
}

/// A JavaScript error is its message, then the lines of its stack.
fn split_stack(text: &str) -> (Option<String>, Option<String>) {
    let at = text
        .match_indices('\n')
        .map(|(at, _)| at)
        .find(|at| text[*at..].trim_start().starts_with("at "))
        .unwrap_or(text.len());
    let part = |text: &str| join_nonempty(&[text.to_string()]);
    (part(&text[..at]), part(&text[at..]))
}

/// Drops the terminal colors a test tool puts in its messages.
fn without_colors(text: &str) -> String {
    let mut parts = text.split("\u{1b}[");
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let codes = part.find(|c: char| !(c.is_ascii_digit() || c == ';'));
        out.push_str(codes.map_or("", |end| {
            part[end..].strip_prefix('m').unwrap_or(&part[end..])
        }));
    }
    out
}

/// Parse a JUnit XML report. Returns `None` when the file is not XML.
pub(crate) fn parse_junit_report(raw: &str) -> Option<RunnerTestReport> {
    use xmlparser::{ElementEnd, Token, Tokenizer};

    #[derive(Default)]
    struct Case {
        suite: String,
        name: String,
        duration_ms: Option<i64>,
        failed: bool,
        skipped: bool,
        messages: Vec<String>,
        details: Vec<String>,
    }

    let mut report = RunnerTestReport::default();
    let mut suites: Vec<String> = Vec::new();
    let mut element = String::new();
    let mut attrs: HashMap<String, String> = HashMap::new();
    let mut case: Option<Case> = None;
    let mut capturing = false;
    let mut saw_testcase_root = false;

    let finish = |case: Case, report: &mut RunnerTestReport| {
        report.total += 1;
        report.duration_ms += case.duration_ms.unwrap_or(0);
        if case.failed {
            report.failed += 1;
            report.failures.push(RunnerTestFailure {
                suite: case.suite,
                name: case.name,
                message: join_nonempty(&case.messages),
                stack_trace: join_nonempty(&case.details),
                duration_ms: case.duration_ms,
            });
        } else if case.skipped {
            report.skipped += 1;
        } else {
            report.passed += 1;
        }
    };

    for token in Tokenizer::from(raw) {
        match token.ok()? {
            Token::ElementStart { local, .. } => {
                element = local.as_str().to_string();
                attrs.clear();
            }
            Token::Attribute { local, value, .. } => {
                attrs.insert(local.as_str().to_string(), unescape(value.as_str()));
            }
            Token::ElementEnd { end, .. } => match end {
                ElementEnd::Open | ElementEnd::Empty => {
                    let empty = matches!(end, ElementEnd::Empty);
                    match element.as_str() {
                        "testsuites" => saw_testcase_root = true,
                        "testsuite" => {
                            saw_testcase_root = true;
                            if !empty {
                                suites.push(attrs.get("name").cloned().unwrap_or_default());
                            }
                        }
                        "testcase" => {
                            saw_testcase_root = true;
                            let suite = attrs
                                .get("classname")
                                .filter(|name| !name.is_empty())
                                .cloned()
                                .or_else(|| suites.last().cloned())
                                .unwrap_or_default();
                            let new_case = Case {
                                suite,
                                name: attrs.get("name").cloned().unwrap_or_default(),
                                duration_ms: attrs
                                    .get("time")
                                    .and_then(|time| time.trim().parse::<f64>().ok())
                                    .map(|seconds| (seconds * 1000.0).round() as i64),
                                ..Default::default()
                            };
                            if empty {
                                finish(new_case, &mut report);
                            } else {
                                case = Some(new_case);
                            }
                        }
                        "failure" | "error" => {
                            if let Some(case) = case.as_mut() {
                                case.failed = true;
                                if let Some(message) = attrs.get("message") {
                                    case.messages.push(message.clone());
                                }
                                capturing = !empty;
                            }
                        }
                        "skipped" => {
                            if let Some(case) = case.as_mut() {
                                case.skipped = true;
                            }
                        }
                        _ => {}
                    }
                }
                ElementEnd::Close(_, local) => match local.as_str() {
                    "testsuite" => {
                        suites.pop();
                    }
                    "testcase" => {
                        if let Some(case) = case.take() {
                            finish(case, &mut report);
                        }
                    }
                    "failure" | "error" => capturing = false,
                    _ => {}
                },
            },
            Token::Text { text } if capturing => {
                if let Some(case) = case.as_mut() {
                    case.details.push(unescape(text.as_str()));
                }
            }
            Token::Cdata { text, .. } if capturing => {
                if let Some(case) = case.as_mut() {
                    case.details.push(text.as_str().to_string());
                }
            }
            _ => {}
        }
    }
    saw_testcase_root.then_some(report)
}

fn unescape(value: &str) -> String {
    if !value.contains('&') {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let Some(end) = rest.find(';') else { break };
        let entity = &rest[1..end];
        let decoded = match entity {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        match decoded {
            Some(ch) => {
                out.push(ch);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TempDir;

    const DART_JSON: &str = r#"{"protocolVersion":"0.1.1","runnerVersion":null,"pid":1,"type":"start","time":0}
{"suite":{"id":0,"platform":"vm","path":"/ws/test/login_test.dart"},"type":"suite","time":0}
{"test":{"id":1,"name":"loading /ws/test/login_test.dart","suiteID":0,"groupIDs":[],"metadata":{"skip":false,"skipReason":null}},"type":"testStart","time":1}
{"testID":1,"result":"success","skipped":false,"hidden":true,"type":"testDone","time":200}
{"test":{"id":3,"name":"login shows an error for a bad password","suiteID":0,"groupIDs":[2],"metadata":{"skip":false}},"type":"testStart","time":210}
{"testID":3,"error":"Expected: 'Wrong password'\n  Actual: 'Welcome'","stackTrace":"package:app/login_test.dart 12:5","isFailure":true,"type":"error","time":250}
{"testID":3,"result":"failure","skipped":false,"hidden":false,"type":"testDone","time":260}
{"test":{"id":4,"name":"login signs in","suiteID":0,"groupIDs":[2],"metadata":{"skip":false}},"type":"testStart","time":261}
{"testID":4,"result":"success","skipped":false,"hidden":false,"type":"testDone","time":300}
{"test":{"id":5,"name":"login remembers me","suiteID":0,"groupIDs":[2],"metadata":{"skip":true}},"type":"testStart","time":301}
{"testID":5,"result":"success","skipped":true,"hidden":false,"type":"testDone","time":302}
{"suite":{"id":6,"platform":"vm","path":"/ws/test/broken_test.dart"},"type":"suite","time":303}
{"test":{"id":7,"name":"loading /ws/test/broken_test.dart","suiteID":6,"groupIDs":[],"metadata":{"skip":false}},"type":"testStart","time":303}
{"testID":7,"error":"Failed to load: compile error","stackTrace":"","isFailure":false,"type":"error","time":400}
{"testID":7,"result":"error","skipped":false,"hidden":false,"type":"testDone","time":401}
{"success":false,"type":"done","time":450}
"#;

    #[test]
    fn dart_json_counts_tests_and_keeps_failure_messages() {
        let report = parse_dart_json_report(DART_JSON).unwrap();
        assert_eq!(
            (report.total, report.passed, report.failed, report.skipped),
            (4, 1, 2, 1)
        );
        assert_eq!(report.duration_ms, 450);
        let failure = &report.failures[0];
        assert_eq!(failure.suite, "/ws/test/login_test.dart");
        assert_eq!(failure.name, "login shows an error for a bad password");
        assert_eq!(
            failure.message.as_deref(),
            Some("Expected: 'Wrong password'\n  Actual: 'Welcome'")
        );
        assert_eq!(
            failure.stack_trace.as_deref(),
            Some("package:app/login_test.dart 12:5")
        );
        assert_eq!(failure.duration_ms, Some(50));
        assert_eq!(report.failures[1].name, "loading /ws/test/broken_test.dart");
        assert_eq!(report.failures[1].stack_trace, None);
    }

    #[test]
    fn junit_reads_failures_errors_and_skips() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="LoginTests" tests="4">
    <testcase classname="app.LoginTests" name="signs in" time="0.25"/>
    <testcase name="rejects &quot;bad&quot; password" time="1.5">
      <failure message="expected &lt;error&gt;" type="AssertionError"><![CDATA[at LoginTests.kt:12]]></failure>
    </testcase>
    <testcase name="crashes"><error message="boom">trace &amp; more</error></testcase>
    <testcase name="later"><skipped/></testcase>
  </testsuite>
</testsuites>"#;
        let report = parse_junit_report(xml).unwrap();
        assert_eq!(
            (report.total, report.passed, report.failed, report.skipped),
            (4, 1, 2, 1)
        );
        assert_eq!(report.duration_ms, 1750);
        let failure = &report.failures[0];
        assert_eq!(failure.suite, "LoginTests");
        assert_eq!(failure.name, "rejects \"bad\" password");
        assert_eq!(failure.message.as_deref(), Some("expected <error>"));
        assert_eq!(failure.stack_trace.as_deref(), Some("at LoginTests.kt:12"));
        assert_eq!(
            report.failures[1].stack_trace.as_deref(),
            Some("trace & more")
        );
    }

    #[test]
    fn non_junit_xml_is_ignored() {
        assert!(parse_junit_report("<plist><dict/></plist>").is_none());
        assert!(parse_junit_report("not xml <<<").is_none());
        assert!(parse_dart_json_report(r#"{"coverage":[]}"#).is_none());
    }

    #[test]
    fn file_reporter_is_added_only_to_plain_test_commands() {
        let path = Path::new("/tmp/reports/build-2.json");
        assert_eq!(
            with_test_file_reporter("fvm flutter test --coverage", path),
            "fvm flutter test --coverage '--file-reporter=json:/tmp/reports/build-2.json'"
        );
        assert_eq!(
            with_test_file_reporter("dart test test/unit", path),
            "dart test test/unit '--file-reporter=json:/tmp/reports/build-2.json'"
        );
        assert_eq!(
            with_test_file_reporter("cd 'apps/shop' && flutter test", path),
            "cd 'apps/shop' && flutter test '--file-reporter=json:/tmp/reports/build-2.json'"
        );
        for unchanged in [
            "fvm flutter build apk",
            "fvm flutter test && echo done",
            "fvm flutter test | tee out.txt",
            "fvm flutter test --file-reporter json:mine.json",
            "melos run test",
        ] {
            assert_eq!(with_test_file_reporter(unchanged, path), unchanged);
        }
    }

    #[test]
    fn collect_merges_reports_strips_workspace_and_clears_dir() {
        let root = std::env::temp_dir().join(format!("oore-test-reports-{}", std::process::id()));
        let dir = root.join("reports");
        let workspace = root.join("ws");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        let ws = workspace.display().to_string();
        std::fs::write(dir.join("a.json"), DART_JSON.replace("/ws", &ws)).unwrap();
        std::fs::write(
            dir.join("b.xml"),
            r#"<testsuite name="s"><testcase name="x"/></testsuite>"#,
        )
        .unwrap();
        std::fs::write(dir.join("notes.txt"), "ignored").unwrap();

        let workspaces = [workspace];
        let mut sent = SentReports::default();
        let (report, unreadable) =
            collect_test_reports(&dir, &workspaces, "build-2", &[], &mut sent, str::to_string);
        assert_eq!(unreadable, ["notes.txt"]);
        let report = report.unwrap();
        assert_eq!(report.step, "build-2");
        assert_eq!((report.total, report.passed, report.failed), (5, 2, 2));
        assert_eq!(report.failures[0].suite, "test/login_test.dart");
        assert_eq!(report.failures[1].name, "loading test/broken_test.dart");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let (report, unreadable) =
            collect_test_reports(&dir, &workspaces, "build-3", &[], &mut sent, str::to_string);
        assert!(report.is_none() && unreadable.is_empty());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn secrets_are_masked_before_failure_text_is_cut() {
        let dir = std::env::temp_dir().join(format!("oore-test-mask-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = "sk_live_0123456789abcdef";
        // The secret starts 8 bytes before the cut.
        let message = format!("{}{secret} tail", "x".repeat(MAX_MESSAGE_BYTES - 8));
        std::fs::write(
            dir.join("r.xml"),
            format!(
                r#"<testsuite name="s"><testcase name="t {secret}"><failure message="{message}">{message}</failure></testcase></testsuite>"#
            ),
        )
        .unwrap();
        let report = collect_test_reports(
            &dir,
            &[],
            "build-1",
            &[],
            &mut SentReports::default(),
            |text| text.replace(secret, "***"),
        )
        .0
        .unwrap();
        let failure = &report.failures[0];
        assert_eq!(failure.name, "t ***");
        for text in [&failure.message, &failure.stack_trace] {
            let text = text.as_deref().unwrap();
            assert!(!text.contains(&secret[..8]), "secret prefix leaked");
            assert!(text.contains("***"));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn javascript_tests_report_without_setup() {
        let workspace = TempDir::new("oore-script-tests");
        workspace.write(
            "package.json",
            r#"{"scripts":{"test":"cross-env TZ=UTC jest --ci","unit":"vitest run","lint":"eslint .","all":"jest && eslint .","junit":"jest --reporters=jest-junit"}}"#,
        );
        let run = |command: &str| {
            with_script_test_reporter(command, workspace.path(), Path::new("/w/r.json"))
        };
        let jest = "--json '--outputFile=/w/r.json'";
        let vitest = "--reporter=default --reporter=json '--outputFile.json=/w/r.json'";
        for (command, expected) in [
            ("npm test", format!("npm test -- {jest}")),
            (
                "npm test -- --coverage",
                format!("npm test -- --coverage {jest}"),
            ),
            ("npm run unit", format!("npm run unit -- {vitest}")),
            ("yarn test", format!("yarn test {jest}")),
            ("pnpm run unit", format!("pnpm run unit {vitest}")),
            ("npx jest src", format!("npx jest src {jest}")),
            ("yarn jest", format!("yarn jest {jest}")),
            (
                "pnpm exec vitest run",
                format!("pnpm exec vitest run {vitest}"),
            ),
        ] {
            assert_eq!(run(command), expected);
        }
        workspace.write(
            "apps/shop/package.json",
            r#"{"scripts":{"test":"vitest run"}}"#,
        );
        assert_eq!(
            run("cd apps/shop && npm test"),
            format!("cd apps/shop && npm test -- {vitest}")
        );
        for unchanged in [
            "cd apps/shop && npm test && npm run lint",
            "cd apps/none && npm test",
            "cd $APP && npm test",
            "npm ci",
            "npm run lint",
            "npm run all",
            "npm run junit",
            "npm run missing",
            "yarn install",
            "npm test && npm run lint",
            "npx jest --json",
            "npx eslint .",
        ] {
            assert_eq!(run(unchanged), unchanged);
        }
    }

    #[test]
    fn jest_reports_failed_tests_and_files_that_do_not_load() {
        let raw = r#"{"numTotalTests":4,"testResults":[
            {"name":"/ws/cart.test.js","status":"failed","startTime":1000,"endTime":1400.6,"message":"","assertionResults":[
                {"fullName":"cart adds","status":"passed","duration":3},
                {"fullName":"cart totals","status":"failed","duration":4.6,"failureMessages":["Error: \u001b[31mexpected 2\u001b[39m\n    at Object.toEqual (/ws/cart.test.js:1:91)"]},
                {"fullName":"cart later","status":"pending"},{"fullName":"cart soon","status":"todo"}]},
            {"name":"/ws/b.test.js","status":"failed","startTime":1100,"endTime":1200,"message":"Cannot find module './nope'","assertionResults":[]}]}"#;
        let report = parse_jest_report(raw).unwrap();
        assert_eq!(
            (report.total, report.passed, report.failed, report.skipped),
            (5, 1, 2, 2)
        );
        assert_eq!(report.duration_ms, 401);
        let test = &report.failures[0];
        assert_eq!(test.message.as_deref(), Some("Error: expected 2"));
        assert_eq!(
            test.stack_trace.as_deref(),
            Some("at Object.toEqual (/ws/cart.test.js:1:91)")
        );
        assert_eq!(test.duration_ms, Some(5));
        let file = &report.failures[1];
        assert_eq!(file.suite, "/ws/b.test.js");
        assert_eq!(file.message.as_deref(), Some("Cannot find module './nope'"));
        assert!(parse_jest_report("{}").is_none());
    }

    #[test]
    fn gradle_results_are_sent_once_unless_the_step_picked_its_own() {
        const XML: &str = r#"<testsuite name="CartTest"><testcase name="adds"/></testsuite>"#;
        let workspace = TempDir::new("oore-gradle-results");
        let dir = workspace.join(TEST_REPORTS_SUBDIR);
        let mut sent = SentReports::default();
        let mut collect = || {
            collect_test_reports(
                &dir,
                &[],
                "Tests",
                &gradle_reports(workspace.path()),
                &mut sent,
                str::to_string,
            )
            .0
            .map(|report| report.total)
        };
        workspace.write("node_modules/lib/build/test-results/test/TEST-Lib.xml", XML);
        workspace.write("app/build/test-results/test/binary/output.xml", XML);
        assert_eq!(collect(), None);

        workspace.write(
            "app/build/test-results/testDebugUnitTest/TEST-CartTest.xml",
            XML,
        );
        workspace.write(
            "build/app/outputs/androidTest-results/connected/debug/TEST-Pixel.xml",
            XML.replace("adds", "opens"),
        );
        assert_eq!(collect(), Some(2));
        // Gradle's files are still there after the next step.
        assert_eq!(collect(), None);

        // A step that copies the same results itself does not count them twice.
        let copied = XML.replace("adds", "removes");
        workspace.write("app/build/test-results/test/TEST-New.xml", &copied);
        workspace.write(".oore/test-reports/new.xml", &copied);
        assert_eq!(collect(), Some(1));
        assert_eq!(collect(), None);
    }

    #[test]
    fn unescape_handles_numeric_and_unknown_entities() {
        assert_eq!(unescape("a &#65;&#x42; &bogus; &"), "a AB &bogus; &");
    }
}
