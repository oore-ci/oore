//! `oore api`: call any operation of the Oore API, by method and path or by
//! operation ID, with the saved login, like `gh api`.

use std::collections::BTreeMap;

use anyhow::Context;
use clap::Args;

use crate::build_commands::{Api, ApiConnectionArgs};
use crate::cli_contract::{CliError, print_json};
use oore_ops::contract::{self, OPERATIONS, Operation};

const METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

#[derive(Debug, Args)]
#[command(after_help = "Examples:
  oore api GET '/v1/builds?limit=5'
  oore api list_builds -q limit=5 -q status=failed
  oore api get_build -p build_id=Kite#12
  oore api POST /v1/builds/b_123/cancel
  oore api update_release_notes -p project_id=p1 -p version_name=1.2.0 -f text='Fixes'
  oore api list_projects --paginate
  oore api create_project --describe
  oore api --list --tag Builds")]
pub(crate) struct ApiArgs {
    /// An operation ID such as list_builds, or an HTTP method followed by a
    /// path. A path alone is a GET.
    #[arg(value_name = "METHOD|OPERATION")]
    target: Option<String>,

    /// The path, such as /v1/builds, when the first argument is a method.
    #[arg(value_name = "PATH")]
    path: Option<String>,

    /// A path parameter, as key=value, for an operation ID's path. Apps,
    /// pipelines and builds go by name or number too, such as build_id=Kite#12.
    #[arg(short = 'p', long = "path-param", value_name = "KEY=VALUE")]
    path_params: Vec<String>,

    /// A query parameter, as key=value. Repeat for several.
    #[arg(short = 'q', long = "query", value_name = "KEY=VALUE")]
    query: Vec<String>,

    /// A string field of the JSON body, as key=value. On GET it becomes a
    /// query parameter.
    #[arg(short = 'f', long = "field", value_name = "KEY=VALUE")]
    fields: Vec<String>,

    /// A typed field of the JSON body, as key=value, where the value is
    /// JSON: true, 3, null, ["a"] or {"a": 1}.
    #[arg(short = 'F', long = "typed-field", value_name = "KEY=VALUE")]
    typed_fields: Vec<String>,

    /// Read the request body from a file, or `-` for standard input.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["fields", "typed_fields"])]
    input: Option<String>,

    /// Follow limit and offset lists until `total` is reached, and print one
    /// merged answer.
    #[arg(long)]
    paginate: bool,

    /// Write the answer to this file instead of printing it, for downloads.
    #[arg(short = 'o', long, value_name = "FILE")]
    output: Option<std::path::PathBuf>,

    /// List the operations instead of calling one.
    #[arg(long)]
    list: bool,

    /// Say what the operation takes and answers with instead of calling it.
    /// Also takes the name of a schema that another description mentions.
    #[arg(long, conflicts_with_all = ["list", "path"], requires = "target")]
    describe: bool,

    /// With --list, only operations with this tag, such as Builds.
    #[arg(long, requires = "list")]
    tag: Option<String>,

    /// When the token must ask a person first, wait for their answer instead of
    /// exiting 2.
    #[arg(long)]
    wait: bool,

    #[command(flatten)]
    connection: ApiConnectionArgs,

    /// Answers are JSON already; with --json a failure is a JSON object on
    /// stderr too.
    #[arg(long)]
    json: bool,
}

fn key_value(raw: &str, flag: &str) -> anyhow::Result<(String, String)> {
    let (key, value) = raw
        .split_once('=')
        .ok_or_else(|| CliError::usage(format!("{flag} '{raw}' is not in the form key=value")))?;
    let key = key.trim();
    if key.is_empty() {
        return Err(CliError::usage(format!("{flag} '{raw}' has no key")).into());
    }
    Ok((key.to_string(), value.to_string()))
}

/// Puts the path parameters into an operation's path template.
fn fill_path(template: &str, params: &BTreeMap<String, String>) -> anyhow::Result<String> {
    let mut out = String::new();
    let mut missing = Vec::new();
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let end = rest[start..]
            .find('}')
            .map(|end| start + end)
            .context("the operation's path is not valid")?;
        let name = &rest[start + 1..end];
        match params.get(name) {
            Some(value) => out.push_str(
                &url::form_urlencoded::byte_serialize(value.as_bytes())
                    .collect::<String>()
                    .replace('+', "%20"),
            ),
            None => missing.push(name.to_string()),
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    if !missing.is_empty() {
        let flags = missing
            .iter()
            .map(|name| format!("-p {name}=..."))
            .collect::<Vec<_>>()
            .join(" ");
        return Err(CliError::usage(format!("{template} needs {flags}")).into());
    }
    Ok(out)
}

/// The operation with this ID, or an error that names those that fit.
fn operation(id: &str) -> anyhow::Result<&'static Operation> {
    contract::operation(id).ok_or_else(|| {
        let found =
            crate::find_command::find(&crate::help::command(), &id.replace('_', " "), usize::MAX);
        let close: Vec<&str> = found
            .iter()
            .filter_map(|found| found.command.strip_prefix("oore api "))
            .take(5)
            .collect();
        CliError::usage(format!("no operation is called '{id}'"))
            .with_hint(if close.is_empty() {
                "Run `oore api --list` to see the operations.".to_string()
            } else {
                format!("Did you mean {}?", close.join(", "))
            })
            .into()
    })
}

/// A call with a place for everything it needs.
fn example(operation: &Operation) -> String {
    let mut line = format!("oore api {}", operation.id);
    let required = |schema: &serde_json::Value| -> Vec<String> {
        let names = schema["required"].as_array().into_iter().flatten();
        names
            .filter_map(|name| name.as_str().map(str::to_string))
            .collect()
    };
    for name in required(&operation.parameters) {
        let flag = if operation.in_path.contains(&name) {
            "-p"
        } else {
            "-q"
        };
        line.push_str(&format!(" {flag} {name}=..."));
    }
    if let Some(body) = operation.body() {
        for name in required(&body) {
            let flag = if body["properties"][&name]["type"] == "string" {
                "-f"
            } else {
                "-F"
            };
            line.push_str(&format!(" {flag} {name}=..."));
        }
    }
    line
}

/// One row for each field, with inner fields as `outer.inner`.
fn field_rows(schema: &serde_json::Value, outer: &str, rows: &mut Vec<Vec<String>>) {
    for (name, field) in schema["properties"].as_object().into_iter().flatten() {
        let name = format!("{outer}{name}");
        let is_list = field["items"].is_object();
        let of = if is_list { &field["items"] } else { field };
        let kind = match (of["schema"].as_str(), of["type"].as_str()) {
            (Some(schema), _) => schema,
            (None, Some(kind)) => kind,
            (None, None) if of["enum"].is_array() => "string",
            (None, None) => "any",
        };
        let is_required = schema["required"].as_array().is_some_and(|required| {
            required
                .iter()
                .any(|r| *r == *name.trim_start_matches(outer))
        });
        let mut about: Vec<String> = Vec::new();
        if is_required {
            about.push("Required.".into());
        }
        if let Some(allowed) = of["enum"].as_array() {
            let allowed: Vec<&str> = allowed.iter().filter_map(|value| value.as_str()).collect();
            about.push(format!("One of {}.", allowed.join(", ")));
        }
        if let Some(text) = field["description"].as_str() {
            about.push(text.split_whitespace().collect::<Vec<_>>().join(" "));
        }
        rows.push(vec![
            name.clone(),
            format!("{kind}{}", if is_list { "[]" } else { "" }),
            about.join(" "),
        ]);
        let inner = if is_list {
            format!("{name}[].")
        } else {
            format!("{name}.")
        };
        field_rows(of, &inner, rows);
    }
}

fn describe(name: &str, json: bool) -> anyhow::Result<()> {
    use oore_ops::text::render_table;
    let table = |schema: &serde_json::Value| {
        let mut rows = Vec::new();
        field_rows(schema, "", &mut rows);
        render_table(&["FIELD", "TYPE", "WHAT IT IS"], &rows)
    };
    if contract::operation(name).is_none()
        && let Some(schema) = contract::schema(name)
    {
        if json {
            return print_json(&schema);
        }
        print!("{}", table(&schema));
        return Ok(());
    }
    let operation = operation(name)?;
    let example = example(operation);
    if json {
        let mut value = operation.describe();
        value["example"] = example.into();
        return print_json(&value);
    }
    println!(
        "{}  ({} {})",
        operation.summary, operation.method, operation.path
    );
    if !operation.about.is_empty() {
        println!("\n{}", operation.about);
    }
    println!("\n  {example}");
    if operation.parameters["properties"]
        .as_object()
        .is_some_and(|fields| !fields.is_empty())
    {
        println!("\nParameters (-p in the path, -q in the query)");
        print!("{}", table(&operation.parameters));
    }
    if let Some(body) = operation.body() {
        println!("\nBody (-f for text, -F for JSON, --input for a whole file)");
        print!("{}", table(&body));
    }
    if !operation.returns.is_empty() {
        println!("\nAnswers with {}", operation.returns.join(", "));
    }
    Ok(())
}

/// The method and path a call goes to.
fn target(args: &ApiArgs) -> anyhow::Result<(reqwest::Method, String)> {
    let first = args.target.as_deref().map(str::trim).unwrap_or_default();
    if first.is_empty() {
        return Err(
            CliError::usage("name an operation ID, or a method and a path")
                .with_hint("Run `oore api --list` to see the operations.")
                .into(),
        );
    }
    let mut params = BTreeMap::new();
    for raw in &args.path_params {
        let (key, value) = key_value(raw, "-p")?;
        params.insert(key, value);
    }
    if METHODS.contains(&first.to_ascii_uppercase().as_str()) {
        let path = args
            .path
            .as_deref()
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| CliError::usage(format!("{first} needs a path, such as /v1/builds")))?;
        let path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        let path = if path.contains('{') {
            fill_path(&path, &params)?
        } else {
            path
        };
        let method = reqwest::Method::from_bytes(first.to_ascii_uppercase().as_bytes())?;
        return Ok((method, path));
    }
    if args.path.is_some() {
        return Err(CliError::usage(format!(
            "'{first}' is not an HTTP method; an operation ID takes no path"
        ))
        .into());
    }
    let operation = operation(first)?;
    let method = reqwest::Method::from_bytes(operation.method.as_bytes())?;
    Ok((method, fill_path(&operation.path, &params)?))
}

fn body(args: &ApiArgs) -> anyhow::Result<Option<Vec<u8>>> {
    if let Some(input) = args.input.as_deref() {
        let bytes = if input == "-" {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut std::io::stdin(), &mut bytes)
                .context("failed to read standard input")?;
            bytes
        } else {
            std::fs::read(input).with_context(|| format!("failed to read {input}"))?
        };
        return Ok(Some(bytes));
    }
    if args.fields.is_empty() && args.typed_fields.is_empty() {
        return Ok(None);
    }
    let mut object = serde_json::Map::new();
    for raw in &args.fields {
        let (key, value) = key_value(raw, "-f")?;
        object.insert(key, serde_json::Value::String(value));
    }
    for raw in &args.typed_fields {
        let (key, value) = key_value(raw, "-F")?;
        let value = serde_json::from_str(&value).unwrap_or(serde_json::Value::String(value));
        object.insert(key, value);
    }
    Ok(Some(serde_json::to_vec(&object)?))
}

/// The array a list answer holds, such as `builds` in `{"builds", "total"}`.
fn list_field(value: &serde_json::Value) -> Option<String> {
    let object = value.as_object()?;
    object.get("total")?.as_i64()?;
    let arrays: Vec<&String> = object
        .iter()
        .filter(|(_, value)| value.is_array())
        .map(|(key, _)| key)
        .collect();
    (arrays.len() == 1).then(|| arrays[0].clone())
}

fn list_operations(args: &ApiArgs) -> anyhow::Result<()> {
    let operations = OPERATIONS.iter().filter(|operation| {
        args.tag
            .as_deref()
            .is_none_or(|tag| operation.area.eq_ignore_ascii_case(tag.trim()))
    });
    if args.json {
        let operations: Vec<_> = operations
            .map(|operation| {
                serde_json::json!({
                    "id": operation.id,
                    "method": operation.method,
                    "path": operation.path,
                    "summary": operation.summary,
                    "tags": [operation.area],
                })
            })
            .collect();
        return print_json(&operations);
    }
    let rows: Vec<Vec<String>> = operations
        .map(|operation| {
            vec![
                operation.id.clone(),
                operation.method.clone(),
                operation.path.clone(),
                operation.summary.clone(),
            ]
        })
        .collect();
    print!(
        "{}",
        oore_ops::text::render_table(&["OPERATION", "METHOD", "PATH", "SUMMARY"], &rows)
    );
    Ok(())
}

/// A successful answer.
struct Answer {
    is_json: bool,
    bytes: Vec<u8>,
}

async fn call(
    api: &Api,
    method: &reqwest::Method,
    path: &str,
    query: &[(String, String)],
    body: Option<&[u8]>,
) -> anyhow::Result<Answer> {
    let mut request = api.client.request(method.clone(), api.url(path));
    if !query.is_empty() {
        request = request.query(query);
    }
    if let Some(body) = body {
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_vec());
    }
    let response = api.execute(request).await?;
    let mut status = response.status().as_u16();
    let mut is_json = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("json"));
    let mut bytes = response
        .bytes()
        .await
        .context("failed to read the answer")?
        .to_vec();
    if let Some(approval) =
        crate::approval_wait::pending_approval(status, &String::from_utf8_lossy(&bytes))
    {
        let (answered, body) = crate::approval_wait::settle(api, approval).await?;
        (status, is_json, bytes) = (answered, true, body.into_bytes());
    }
    if (200..300).contains(&status) {
        return Ok(Answer { is_json, bytes });
    }
    let text = String::from_utf8_lossy(&bytes);
    Err(CliError::from_api(status, &format!("{method} {path}"), &text).into())
}

/// Puts IDs in place of the names of apps, pipelines and builds. Only for an
/// operation ID: a method and path go out as they were written.
async fn resolve_names(api: &Api, args: &mut ApiArgs) -> anyhow::Result<()> {
    let cx = crate::ops::context(api);
    let ApiArgs {
        path_params,
        query,
        fields,
        ..
    } = args;
    for pair in path_params.iter_mut().chain(query).chain(fields) {
        if let Some((field, value)) = pair.split_once('=') {
            let id = oore_ops::names::id_for(&cx, field, value)
                .await
                .map_err(crate::ops::into_cli)?;
            *pair = format!("{field}={id}");
        }
    }
    Ok(())
}

pub(crate) async fn handle_api(mut args: ApiArgs) -> anyhow::Result<()> {
    if args.list {
        return list_operations(&args);
    }
    if let (true, Some(target)) = (args.describe, args.target.as_deref()) {
        return describe(target.trim(), args.json);
    }
    crate::approval_wait::wait_for_approval(args.wait);
    if args.path.is_none() {
        // A path alone is read.
        args.path = args.target.take_if(|target| target.starts_with('/'));
        if args.path.is_some() {
            args.target = Some("GET".into());
        }
    }
    // Says what is missing before anything goes out.
    target(&args)?;
    let api = Api::connect(&args.connection)?;
    if args.path.is_none() {
        resolve_names(&api, &mut args).await?;
    }
    let (method, path) = target(&args)?;
    let mut query = Vec::new();
    for raw in &args.query {
        query.push(key_value(raw, "-q")?);
    }
    let mut body = body(&args)?;
    if method == reqwest::Method::GET && args.input.is_none() && body.is_some() {
        for raw in &args.fields {
            query.push(key_value(raw, "-f")?);
        }
        for raw in &args.typed_fields {
            query.push(key_value(raw, "-F")?);
        }
        body = None;
    }

    if args.paginate {
        let page_size = query
            .iter()
            .find(|(key, _)| key == "limit")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(100);
        query.retain(|(key, _)| key != "limit" && key != "offset");
        let mut merged: Option<serde_json::Value> = None;
        let mut field: Option<String> = None;
        let mut offset = 0usize;
        loop {
            let mut page_query = query.clone();
            page_query.push(("limit".into(), page_size.to_string()));
            page_query.push(("offset".into(), offset.to_string()));
            let response = call(&api, &method, &path, &page_query, body.as_deref()).await?;
            let page: serde_json::Value = serde_json::from_slice(&response.bytes)
                .context("--paginate needs a JSON list answer")?;
            let name = field.clone().or_else(|| list_field(&page)).ok_or_else(|| {
                CliError::usage("--paginate needs an answer with `total` and one list")
            })?;
            let items = page[&name].as_array().cloned().unwrap_or_default();
            let total = page["total"].as_i64().unwrap_or(0);
            offset += items.len();
            match merged.as_mut() {
                None => merged = Some(page),
                Some(merged) => {
                    if let Some(list) = merged[&name].as_array_mut() {
                        list.extend(items.iter().cloned());
                    }
                }
            }
            field = Some(name);
            if items.is_empty() || i64::try_from(offset).unwrap_or(i64::MAX) >= total {
                break;
            }
        }
        let merged = merged.unwrap_or(serde_json::Value::Null);
        return match &args.output {
            Some(output) => save(output, &serde_json::to_vec_pretty(&merged)?),
            None => print_json(&merged),
        };
    }

    let Answer { is_json, bytes } = call(&api, &method, &path, &query, body.as_deref()).await?;
    if let Some(output) = &args.output {
        return save(output, &bytes);
    }
    if bytes.is_empty() {
        return Ok(());
    }
    if is_json && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
        return print_json(&value);
    }
    use std::io::Write;
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(&bytes)?;
    if !bytes.ends_with(b"\n") {
        writeln!(stdout)?;
    }
    Ok(())
}

fn save(output: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    std::fs::write(output, bytes)
        .with_context(|| format!("failed to write {}", output.display()))?;
    eprintln!("Saved {} ({} bytes)", output.display(), bytes.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(argv: &[&str]) -> ApiArgs {
        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: ApiArgs,
        }
        use clap::Parser;
        Wrapper::parse_from(std::iter::once("oore").chain(argv.iter().copied())).args
    }

    #[test]
    fn a_description_shows_a_call_and_its_fields() {
        let operation = operation("add_project_member").unwrap();
        assert_eq!(
            example(operation),
            "oore api add_project_member -p project_id=... -f user_id=... -f role=..."
        );
        let mut rows = Vec::new();
        field_rows(&operation.body().unwrap(), "", &mut rows);
        let role = rows.iter().find(|row| row[0] == "role").unwrap();
        assert!(role[2].starts_with("Required. One of "), "{role:?}");
    }

    #[test]
    fn an_operation_id_fills_its_path() {
        let (method, path) = target(&args(&["get_build", "-p", "build_id=b 1/x"])).unwrap();
        assert_eq!(method, reqwest::Method::GET);
        assert_eq!(path, "/v1/builds/b%201%2Fx");

        let error = target(&args(&["get_build"])).unwrap_err();
        let failure = crate::cli_contract::describe_failure(&error);
        assert_eq!(failure.exit, crate::cli_contract::exit::USAGE);
        assert!(failure.message.contains("-p build_id=..."));

        let error = target(&args(&["build"])).unwrap_err();
        assert!(
            crate::cli_contract::describe_failure(&error)
                .hint
                .unwrap()
                .contains("Did you mean")
        );
    }

    #[test]
    fn a_method_takes_a_path() {
        let (method, path) = target(&args(&["post", "v1/builds/b1/cancel"])).unwrap();
        assert_eq!(method, reqwest::Method::POST);
        assert_eq!(path, "/v1/builds/b1/cancel");
        assert!(target(&args(&["GET"])).is_err());
        assert!(target(&args(&["list_builds", "/v1/builds"])).is_err());
    }

    #[test]
    fn fields_make_a_json_body() {
        let body = body(&args(&[
            "POST",
            "/x",
            "-f",
            "text=1.2 fixes",
            "-F",
            "count=3",
            "-F",
            "tags=[\"a\"]",
            "-F",
            "word=plain",
        ]))
        .unwrap()
        .unwrap();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            value,
            serde_json::json!({"text": "1.2 fixes", "count": 3, "tags": ["a"], "word": "plain"})
        );
        assert!(super::body(&args(&["GET", "/x"])).unwrap().is_none());
    }

    #[test]
    fn list_answers_are_found_by_total() {
        assert_eq!(
            list_field(&serde_json::json!({"builds": [], "total": 3})),
            Some("builds".to_string())
        );
        assert_eq!(list_field(&serde_json::json!({"builds": []})), None);
    }
}
