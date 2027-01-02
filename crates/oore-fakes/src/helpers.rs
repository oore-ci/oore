//! Small helpers that the tests of several crates share.

/// Writes an executable script through a child process. Written from here,
/// the file is open for writing in this process for a moment, and a test on
/// another thread that starts a program in that moment hands the open file to
/// it. Running the script then fails with "Text file busy".
pub fn write_script(path: &std::path::Path, body: &str) {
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

/// Serves `replies` (status, body) in turn, one per connection; status 0
/// closes the connection without replying. Returns the request lines.
pub async fn mock_play(
    replies: Vec<(u16, &'static str)>,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut seen = Vec::new();
        for (status, body) in replies {
            let Ok(Ok((mut socket, _))) =
                tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept()).await
            else {
                break;
            };
            let mut buf = vec![0u8; 16 * 1024];
            let read = socket.read(&mut buf).await.unwrap();
            let head = String::from_utf8_lossy(&buf[..read]).to_string();
            seen.push(head.lines().next().unwrap_or_default().to_string());
            if status == 0 {
                continue;
            }
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        seen
    });
    (base, server)
}
