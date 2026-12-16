//! The stdio transport (M-007), end to end: the real binary on stdin/stdout,
//! against a fake Simmer admin API. stdout must carry JSON-RPC and nothing
//! else, and the configured grant decides which tools are listed.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

/// A Simmer that answers every request with `{"status":"ok","path":...}` and
/// records the Authorization header it saw.
async fn fake_simmer() -> (String, tokio::sync::mpsc::UnboundedReceiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let tx = tx.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let path = req.split_whitespace().nth(1).unwrap_or("").to_string();
                let auth = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .unwrap_or("")
                    .to_string();
                let _ = tx.send(auth);
                let body = json!({ "status": "ok", "path": path }).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (url, rx)
}

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Server {
    fn start(simmer_url: &str, grant: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_simmer-mcp"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .env("server__transport", "stdio")
            .env("simmer__url", simmer_url)
            .env("simmer__token", "stdio-test-token")
            .env("access__stdioGrant", grant)
            .env("access__stdioActor", "stdio-test")
            .env("log__level", "debug")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn simmer-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    async fn send(&mut self, v: Value) {
        let mut line = v.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    /// The next line on stdout, which must be a JSON-RPC message.
    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        tokio::time::timeout(Duration::from_secs(20), self.stdout.read_line(&mut line))
            .await
            .expect("a reply within 20s")
            .unwrap();
        let v: Value = serde_json::from_str(line.trim())
            .unwrap_or_else(|e| panic!("stdout carried a non-JSON line ({e}): {line:?}"));
        assert_eq!(v["jsonrpc"], "2.0", "not JSON-RPC: {line}");
        v
    }

    async fn initialize(&mut self) {
        self.send(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "stdio-test", "version": "0" }
            }
        }))
        .await;
        let init = self.recv().await;
        assert_eq!(init["result"]["serverInfo"]["name"], "simmer-mcp");
        self.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
            .await;
    }

    async fn tool_names(&mut self) -> Vec<String> {
        self.send(json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }))
            .await;
        let list = self.recv().await;
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    }

    async fn call(&mut self, id: u64, name: &str, args: Value) -> Value {
        self.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": args }
        }))
        .await;
        self.recv().await
    }
}

#[tokio::test]
async fn read_grant_lists_only_read_tools_and_refuses_a_write() {
    let (url, mut seen) = fake_simmer().await;
    let mut s = Server::start(&url, "read");
    s.initialize().await;

    let names = s.tool_names().await;
    assert!(names.contains(&"simmer_health".to_string()));
    assert!(
        !names.contains(&"simmer_pause_route".to_string()),
        "{names:?}"
    );

    let who = s.call(3, "simmer_whoami", json!({})).await;
    let text = who["result"]["content"][0]["text"].as_str().unwrap();
    let who: Value = serde_json::from_str(text).unwrap();
    assert_eq!(who["email"], "stdio-test");
    assert_eq!(who["grant"], "read");

    let health = s.call(4, "simmer_health", json!({})).await;
    assert_eq!(health["result"]["isError"], false, "{health}");
    assert_eq!(
        seen.recv().await.unwrap().trim().to_ascii_lowercase(),
        "authorization: bearer stdio-test-token"
    );

    // A write tool called anyway (it is not listed) is refused in the tool.
    let pause = s
        .call(
            5,
            "simmer_pause_route",
            json!({ "ramp": "main", "route": "warming" }),
        )
        .await;
    assert_eq!(pause["result"]["isError"], true, "{pause}");
    assert!(seen.try_recv().is_err(), "a refused write reached Simmer");

    drop(s.stdin);
    let status = tokio::time::timeout(Duration::from_secs(10), s.child.wait())
        .await
        .expect("exits when stdin closes")
        .unwrap();
    assert!(status.success());
}

#[tokio::test]
async fn write_grant_lists_and_runs_write_tools() {
    let (url, mut seen) = fake_simmer().await;
    let mut s = Server::start(&url, "write");
    s.initialize().await;
    let names = s.tool_names().await;
    assert!(
        names.contains(&"simmer_pause_route".to_string()),
        "{names:?}"
    );

    let pause = s
        .call(
            3,
            "simmer_pause_route",
            json!({ "ramp": "main", "route": "warming" }),
        )
        .await;
    assert_eq!(pause["result"]["isError"], false, "{pause}");
    assert!(seen.recv().await.is_some(), "the write reached Simmer");
}
