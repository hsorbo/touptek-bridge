//! The test harness launches the server; the application itself never launches programs.
//! Every child server runs with an EMPTY PATH.
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

struct Client {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<Value>,
    id: u64,
}
impl Client {
    fn new(capture_dir: Option<&std::path::Path>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_touptek-mcp"));
        command
            .env("PATH", "")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(path) = capture_dir {
            command.arg("--capture-dir").arg(path);
        }
        let mut child = command.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let output = child.stdout.take().unwrap();
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines() {
                let value = serde_json::from_str::<Value>(&line.unwrap())
                    .expect("stdout must contain only MCP JSON");
                if send.send(value).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            input: Some(input),
            output: receive,
            id: 0,
        };
        let initialized = client.request(
            "initialize",
            json!({
                "protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"native-microscope-test","version":"1"}
            }),
        );
        assert_eq!(initialized["result"]["serverInfo"]["name"], "touptek-mcp");
        client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        client
    }
    fn send(&mut self, message: Value) {
        let input = self.input.as_mut().unwrap();
        writeln!(input, "{message}").unwrap();
        input.flush().unwrap();
    }
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        self.send(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}));
        loop {
            let reply = self
                .output
                .recv_timeout(Duration::from_secs(45))
                .expect("MCP response timed out");
            if reply["id"] == self.id {
                return reply;
            }
        }
    }
    fn tool(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }
    fn good(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.tool(name, arguments);
        assert!(response.get("error").is_none(), "{response}");
        let result = &response["result"];
        assert_ne!(result["isError"], true, "{result}");
        result.clone()
    }
    fn bad(&mut self, name: &str, arguments: Value) {
        let response = self.tool(name, arguments);
        assert!(
            response.get("error").is_some() || response["result"]["isError"] == true,
            "{response}"
        );
    }
    fn close(&mut self) {
        drop(self.input.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success());
                return;
            }
            assert!(
                Instant::now() < deadline,
                "Server did not exit after stdin EOF"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
fn data(result: &Value) -> Value {
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[test]
fn stdio_schemas_discovery_and_guards_with_empty_path() {
    let mut client = Client::new(None);
    let listed = client.request("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    let mut names = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    names.sort_unstable();
    assert_eq!(
        names,
        vec![
            "autofocus_once",
            "capture_image",
            "get_capabilities",
            "get_controls",
            "list_microscopes",
            "reset_controls",
            "reset_private_controls",
            "set_controls",
            "set_private_controls"
        ]
    );
    for tool in tools {
        if ["list_microscopes", "get_capabilities", "get_controls"]
            .contains(&tool["name"].as_str().unwrap())
        {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
        }
    }
    assert!(data(&client.good("list_microscopes", json!({})))["microscopes"].is_array());
    // Without consent these are refused before USB only where private writes
    // interrupt video. Elsewhere they would really write, so never send them.
    #[cfg(target_os = "linux")]
    {
        client.bad("autofocus_once", json!({}));
        client.bad(
            "set_private_controls",
            json!({"changes":[{"setting":"hflip","value":1}]}),
        );
        client.bad("reset_private_controls", json!({"settings":["gamma"]}));
    }
    // Out-of-envelope values are refused before any write on every platform.
    client.bad(
        "set_private_controls",
        json!({"changes":[{"setting":"hflip","value":2}],"allow_interrupt_stream":true}),
    );
    // A missing default is rejected before opening USB, even with the interlock set.
    client.bad(
        "reset_private_controls",
        json!({"settings":["af_mode"],"allow_interrupt_stream":true}),
    );
    client.bad("get_controls", json!({"device":"/tmp/not-a-camera"}));
    client.bad("capture_image", json!({"options":{"zoom":2}}));
    client.bad("capture_image", json!({"options":{"timeout_ms":0}}));
    client.close();
}

#[test]
#[ignore = "Requires an attached microscope; native read and actual MJPEG capture, no control writes or USB detach"]
fn hardware_read_and_original_jpeg_with_empty_path() {
    let dir = tempfile::tempdir().unwrap();
    let mut client = Client::new(Some(dir.path()));
    let inventory = data(&client.good("list_microscopes", json!({})));
    let id = inventory["microscopes"][0]["id"]
        .as_str()
        .expect("Connect microscope")
        .to_owned();
    let args = json!({"device":id});
    let before = data(&client.good("get_capabilities", args.clone()));
    assert_eq!(before["identity"]["known_control_profile"], true);
    let controls = data(&client.good("get_controls", args.clone()));
    assert_eq!(controls["controls"].as_array().unwrap().len(), 6);
    client.bad(
        "set_controls",
        json!({"device":id,"changes":[{"setting":"focus","value":-1}]}),
    );
    client.bad("reset_controls", json!({"device":id,"settings":[]}));
    let sizes = before["video"]["formats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|format| format["fourcc"] == "MJPG")
        .unwrap()["sizes"]
        .as_array()
        .unwrap()
        .clone();
    for size in sizes {
        let width = size["width"].as_u64().unwrap();
        let height = size["height"].as_u64().unwrap();
        let result = client.good(
            "capture_image",
            json!({"device":id,"save":true,
        "options":{"width":width,"height":height}}),
        );
        let metadata = data(&result);
        assert_eq!(metadata["frame"]["previous_format_restored"], true);
        #[cfg(target_os = "linux")]
        assert_eq!(
            metadata["processing"],
            "none; original JPEG bytes from the microscope's MJPEG stream"
        );
        #[cfg(target_os = "macos")]
        assert!(
            metadata["processing"]
                .as_str()
                .unwrap()
                .contains("re-encoded")
        );
        let image = result["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["type"] == "image")
            .unwrap();
        assert_eq!(image["mimeType"], "image/jpeg");
        let jpeg = STANDARD.decode(image["data"].as_str().unwrap()).unwrap();
        assert_eq!(
            metadata["frame"]["bytes"].as_u64().unwrap() as usize,
            jpeg.len()
        );
        let path = metadata["saved_path"].as_str().unwrap();
        assert_eq!(std::fs::read(path).unwrap(), jpeg);
        let mut decoder = jpeg_decoder::Decoder::new(jpeg.as_slice());
        let decoded = decoder.decode().expect("Camera JPEG must decode natively");
        let info = decoder.info().unwrap();
        assert_eq!(
            (u64::from(info.width), u64::from(info.height)),
            (width, height)
        );
        assert!(!decoded.is_empty());
        let after = data(&client.good("get_capabilities", args.clone()));
        assert_eq!(
            after["video"]["current_format"],
            before["video"]["current_format"]
        );
        eprintln!(
            "Native capture, empty PATH: {width}x{height}, {} JPEG bytes ({}); previous format restored",
            jpeg.len(),
            metadata["processing"]
        );
    }
    assert_eq!(data(&client.good("get_controls", args)), controls);
    client.close();
}

#[test]
fn application_source_has_no_process_launching() {
    fn check(path: &std::path::Path) {
        for entry in std::fs::read_dir(path).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                check(&path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                let source = std::fs::read_to_string(&path).unwrap();
                for banned in [
                    "std::process",
                    "tokio::process",
                    "Command::new",
                    "libc::system",
                    "libc::exec",
                    "libc::posix_spawn",
                    "libc::fork",
                ] {
                    assert!(
                        !source.contains(banned),
                        "Process-launching API {banned} in {}",
                        path.display()
                    );
                }
            }
        }
    }
    check(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"));
}
