//! `oore mcp` against a stand-in daemon: the headers it adds, and that it
//! answers side by side, honours cancels and survives failures.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const VERSION: &str = "2026-07-28";
const WAIT: Duration = Duration::from_secs(10);

/// What the stand-in daemon saw.
enum Seen {
    Request {
        head: String,
        body: Value,
    },
    /// The caller closed the connection of a request before its answer.
    Closed,
}

/// A daemon that answers by method or tool: `slow` never answers, `off` is
/// the 404 of an instance without MCP, `denied` its 401. Everything else
/// echoes the ID.
fn daemon() -> (String, Receiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let sender = sender.clone();
            std::thread::spawn(move || serve(stream, &sender));
        }
    });
    (url, receiver)
}

fn serve(mut stream: TcpStream, seen: &Sender<Seen>) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if line == "\r\n" {
            break;
        }
        head.push_str(&line.to_ascii_lowercase());
    }
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    let _ = seen.send(Seen::Request {
        head,
        body: body.clone(),
    });

    let id = body["id"].clone();
    let result = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
    let (status, answer) = match (body["method"].as_str(), body["params"]["name"].as_str()) {
        (_, Some("slow")) => {
            let _ = reader.read(&mut [0; 1]);
            let _ = seen.send(Seen::Closed);
            return;
        }
        (_, Some("off")) => ("404 Not Found", String::new()),
        (_, Some("denied")) => (
            "401 Unauthorized",
            json!({"error": "sign in", "code": "unauthorized"}).to_string(),
        ),
        (Some("nope"), _) => (
            "404 Not Found",
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}}).to_string(),
        ),
        (Some("initialize"), _) => ("200 OK", result(json!({"protocolVersion": "2025-06-18"}))),
        (Some("tools/list"), _) => (
            "200 OK",
            result(json!({"tools": [
                {"name": "look", "annotations": {"readOnlyHint": true}},
                {"name": "change", "annotations": {"readOnlyHint": false}},
            ]})),
        ),
        _ if id.is_null() => ("202 Accepted", String::new()),
        _ => ("200 OK", result(json!({"ok": true}))),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
        answer.len()
    );
}

struct Bridge {
    child: Child,
    stdin: Option<ChildStdin>,
    answers: Receiver<Value>,
    seen: Receiver<Seen>,
    _home: tempfile::TempDir,
}

impl Bridge {
    fn start(args: &[&str]) -> Self {
        let (url, seen) = daemon();
        let home = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_oore"))
            .arg("mcp")
            .args(args)
            .env_clear()
            .env("HOME", home.path())
            .env("OORE_CONFIG_FILE", home.path().join("config.json"))
            .env("OORE_URL", url)
            .env("OORE_TOKEN", "token")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let (sender, answers) = mpsc::channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let _ = sender.send(serde_json::from_str(&line.unwrap()).unwrap());
            }
        });
        Self {
            stdin: child.stdin.take(),
            child,
            answers,
            seen,
            _home: home,
        }
    }

    fn write(&mut self, line: &str) {
        writeln!(self.stdin.as_mut().unwrap(), "{line}").unwrap();
    }

    fn answer(&self) -> Value {
        self.answers.recv_timeout(WAIT).unwrap()
    }

    fn request_seen(&self) -> (String, Value) {
        match self.seen.recv_timeout(WAIT).unwrap() {
            Seen::Request { head, body } => (head, body),
            Seen::Closed => panic!("a request was closed"),
        }
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn modern(id: u64, method: &str, mut params: Value) -> String {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string()
}

fn call(id: u64, tool: &str) -> String {
    modern(id, "tools/call", json!({"name": tool, "arguments": {}}))
}

#[test]
fn a_current_client_gets_the_standard_headers() {
    let mut bridge = Bridge::start(&[]);
    bridge.write(&modern(1, "server/discover", json!({})));
    assert_eq!(bridge.answer()["result"]["ok"], true);
    let (head, _) = bridge.request_seen();
    assert!(head.contains("mcp-protocol-version: 2026-07-28\r\n"));
    assert!(head.contains("mcp-method: server/discover\r\n"));
    assert!(!head.contains("mcp-name"));

    bridge.write(&call(2, "look"));
    bridge.answer();
    let (head, _) = bridge.request_seen();
    assert!(head.contains("mcp-method: tools/call\r\n"));
    assert!(head.contains("mcp-name: look\r\n"));

    bridge.write(&modern(
        3,
        "resources/read",
        json!({"uri": "oore://docs/x"}),
    ));
    bridge.answer();
    assert!(
        bridge
            .request_seen()
            .0
            .contains("mcp-name: oore://docs/x\r\n")
    );
}

#[test]
fn an_older_client_gets_the_version_it_settled_on() {
    let mut bridge = Bridge::start(&[]);
    bridge.write(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}"#);
    bridge.write(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    bridge.answer();
    bridge.answer();
    assert!(!bridge.request_seen().0.contains("mcp-protocol-version"));
    let (head, _) = bridge.request_seen();
    assert!(head.contains("mcp-protocol-version: 2025-06-18\r\n"));
    assert!(!head.contains("mcp-method"));
}

#[test]
fn a_slow_request_holds_up_nothing_and_can_be_cancelled() {
    let mut bridge = Bridge::start(&[]);
    bridge.write(&call(1, "slow"));
    bridge.request_seen();
    bridge.write(&call(2, "look"));
    assert_eq!(bridge.answer()["id"], 2);
    bridge.request_seen();

    bridge
        .write(r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}"#);
    assert!(matches!(
        bridge.seen.recv_timeout(WAIT).unwrap(),
        Seen::Closed
    ));
    bridge.write(&call(3, "look"));
    assert_eq!(bridge.answer()["id"], 3);
    assert!(bridge.answers.try_recv().is_err());
}

#[test]
fn failures_are_answers_and_do_not_end_the_bridge() {
    let mut bridge = Bridge::start(&[]);
    let mut error = |line: &str| {
        bridge.write(line);
        bridge.answer()
    };
    // Unknown methods and MCP being off are both 404.
    let unknown = error(&modern(1, "nope", json!({})));
    assert_eq!(unknown["error"]["code"], -32601);
    let off = error(&call(2, "off"));
    assert_eq!(
        (&off["id"], &off["error"]["code"]),
        (&json!(2), &json!(-32603))
    );
    assert!(
        off["error"]["message"]
            .as_str()
            .unwrap()
            .contains("MCP is turned off")
    );
    let denied = error(&call(3, "denied"));
    assert!(
        denied["error"]["message"]
            .as_str()
            .unwrap()
            .contains("oore login")
    );
    assert_eq!(error("{nope")["error"]["code"], -32700);
    assert_eq!(error("[]")["error"]["code"], -32600);
    assert_eq!(error(&call(4, "look"))["result"]["ok"], true);
}

#[test]
fn read_only_refuses_tools_that_change_things() {
    let mut bridge = Bridge::start(&["--read-only"]);
    bridge.write(&call(1, "change"));
    assert_eq!(bridge.answer()["error"]["code"], -32602);
    // Only the tool list was asked for, as the same kind of client.
    let (head, body) = bridge.request_seen();
    assert_eq!(body["method"], "tools/list");
    assert!(head.contains("mcp-method: tools/list\r\n"));
    bridge.write(&call(2, "look"));
    assert_eq!(bridge.answer()["result"]["ok"], true);
    bridge.request_seen();
    bridge.write(&modern(3, "tools/list", json!({})));
    assert_eq!(
        bridge.answer()["result"]["tools"].as_array().unwrap().len(),
        1
    );
}

#[test]
fn it_ends_soon_after_standard_input_does() {
    let mut bridge = Bridge::start(&[]);
    bridge.write(&call(1, "look"));
    bridge.stdin.take();
    // Answers on their way are still written.
    assert_eq!(bridge.answer()["id"], 1);
    assert!(bridge.child.wait().unwrap().success());

    let mut bridge = Bridge::start(&[]);
    bridge.write(&call(1, "slow"));
    bridge.request_seen();
    let start = Instant::now();
    bridge.stdin.take();
    assert!(bridge.child.wait().unwrap().success());
    assert!(start.elapsed() < WAIT);
}
