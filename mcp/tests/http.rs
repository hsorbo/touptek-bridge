//! Real HTTP/CLI tests. Only the test harness launches a child server.
use reqwest::{Client, Response, StatusCode, header};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const TOKEN: &str = "test-only-secret-0123456789abcdef0123456789abcdef";

struct Server {
    child: Child,
    url: String,
    client: Client,
}
impl Server {
    fn start(token: Option<&str>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_touptek-mcp"));
        command
            .args(["--transport", "http", "--listen", "127.0.0.1:0"])
            .env("PATH", "")
            .env_remove("TOUPTEK_MCP_TOKEN")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(token) = token {
            command.env("TOUPTEK_MCP_TOKEN", token);
        }
        let mut child = command.spawn().unwrap();
        let stderr = child.stderr.take().unwrap();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let line = line.unwrap();
                assert!(
                    !line.contains(TOKEN),
                    "Server must not log the bearer token"
                );
                let _ = send.send(line);
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        let address = loop {
            let line = receive
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("HTTP listener did not start");
            if let Some(tail) = line.split("Streamable HTTP on ").nth(1) {
                break tail.split(',').next().unwrap().to_owned();
            }
        };
        Self {
            child,
            url: format!("http://{address}/mcp"),
            client: Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(40))
                .build()
                .unwrap(),
        }
    }
    fn post(&self, method: &str, params: Value, token: Option<&str>) -> reqwest::RequestBuilder {
        let request = self
            .client
            .post(&self.url)
            .header(header::ACCEPT, "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-06-18")
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}));
        if let Some(token) = token {
            request.bearer_auth(token)
        } else {
            request
        }
    }
    async fn call(&self, method: &str, params: Value) -> Value {
        let response = self.post(method, params, Some(TOKEN)).send().await.unwrap();
        good_json(response).await
    }
    fn stop(&mut self) {
        // SAFETY: child.id() identifies this test's live child; SIGINT requests graceful shutdown.
        let status = unsafe { libc::kill(self.child.id() as i32, libc::SIGINT) };
        assert_eq!(status, 0);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            assert!(Instant::now() < deadline, "HTTP server did not shut down");
            thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
async fn good_json(response: Response) -> Value {
    let status = response.status();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    let body = response.text().await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body}");
    let json: Value = serde_json::from_str(&body).expect("Stateless MCP replies should be JSON");
    assert!(json.get("error").is_none(), "{json}");
    json
}
fn tool_data(response: &Value) -> Value {
    assert_ne!(response["result"]["isError"], true, "{response}");
    serde_json::from_str(response["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn http_auth_host_origin_body_limits_and_native_discovery() {
    let mut server = Server::start(Some(TOKEN));
    for token in [None, Some("wrong-token")] {
        let response = server
            .post("tools/list", json!({}), token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(response.headers()[header::WWW_AUTHENTICATE], "Bearer");
    }
    // The same middleware must protect every MCP HTTP method, not just POST.
    for method in [reqwest::Method::GET, reqwest::Method::DELETE] {
        assert_eq!(
            server
                .client
                .request(method, &server.url)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
    }
    let response = server
        .post("tools/list", json!({}), Some(TOKEN))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "Duplicate Authorization headers must be refused"
    );
    let initialized = server
        .call(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"http-test","version":"1"}
            }),
        )
        .await;
    assert_eq!(initialized["result"]["serverInfo"]["name"], "touptek-mcp");
    let tools = server.call("tools/list", json!({})).await;
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 9);
    let (first, second) = tokio::join!(
        server.call(
            "tools/call",
            json!({"name":"list_microscopes","arguments":{}})
        ),
        server.call(
            "tools/call",
            json!({"name":"list_microscopes","arguments":{}})
        )
    );
    assert!(tool_data(&first)["microscopes"].is_array());
    assert!(tool_data(&second)["microscopes"].is_array());
    // HTTP auth doesn't bypass hardware consent (Linux, where private writes
    // interrupt video) or private-value validation (every platform). Neither
    // call may reach the camera, even with one attached.
    #[cfg(target_os = "linux")]
    let refused = server
        .call(
            "tools/call",
            json!({"name":"autofocus_once","arguments":{}}),
        )
        .await;
    #[cfg(not(target_os = "linux"))]
    let refused = server
        .call(
            "tools/call",
            json!({"name":"set_private_controls","arguments":{"changes":[{"setting":"hflip","value":2}]}}),
        )
        .await;
    assert_eq!(refused["result"]["isError"], true);
    let response = server
        .post("tools/list", json!({}), Some(TOKEN))
        .header(header::HOST, "attacker.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = server
        .post("tools/list", json!({}), Some(TOKEN))
        .header(header::ORIGIN, "http://attacker.example")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = server
        .client
        .post(&server.url)
        .bearer_auth(TOKEN)
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .body("x".repeat(1024 * 1024 + 1))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    server.stop();
}

#[tokio::test]
async fn loopback_can_run_without_token() {
    let mut server = Server::start(None);
    let response = server
        .post("tools/list", json!({}), None)
        .send()
        .await
        .unwrap();
    assert_eq!(
        good_json(response).await["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        9
    );
    server.stop();
}

#[test]
fn cli_refuses_ambiguous_wildcard_and_http_options_in_stdio_mode() {
    for args in [
        vec!["--transport", "http", "--listen", "0.0.0.0:0"],
        vec!["--listen", "127.0.0.1:8080"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_touptek-mcp"))
            .args(args)
            .env("PATH", "")
            .env_remove("TOUPTEK_MCP_TOKEN")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
}

#[tokio::test]
#[ignore = "Requires attached microscope; original JPEG over authenticated HTTP, no writes or USB detach"]
async fn native_capture_over_http_with_empty_path() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let mut server = Server::start(Some(TOKEN));
    let inventory = tool_data(
        &server
            .call(
                "tools/call",
                json!({"name":"list_microscopes","arguments":{}}),
            )
            .await,
    );
    let device = inventory["microscopes"][0]["id"]
        .as_str()
        .expect("Connect microscope");
    let result = server
        .call(
            "tools/call",
            json!({"name":"capture_image","arguments":{"device":device}}),
        )
        .await;
    assert_eq!(
        tool_data(&result)["frame"]["previous_format_restored"],
        true
    );
    let image = result["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["type"] == "image")
        .unwrap();
    let bytes = STANDARD.decode(image["data"].as_str().unwrap()).unwrap();
    let mut decoder = jpeg_decoder::Decoder::new(bytes.as_slice());
    decoder.decode().unwrap();
    let info = decoder.info().unwrap();
    assert_eq!((info.width, info.height), (1920, 1080));
    server.stop();
}
