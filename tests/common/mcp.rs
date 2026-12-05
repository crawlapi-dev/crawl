//! A client for `crawl mcp`: the real binary on stdio pipes, every stdout line checked to be
//! JSON-RPC.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(10);

pub struct Mcp {
    child: Child,
    stdin: ChildStdin,
    lines: mpsc::Receiver<Result<Value, String>>,
    id: u64,
}

impl Mcp {
    pub fn start_raw(api_url: &str, home: &Path, temp: &Path, key: Option<&str>) -> Mcp {
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("crawl"));
        command
            .env_clear()
            .env("CRAWLAPI_API_URL", api_url)
            .env("CRAWLAPI_APP_URL", api_url)
            .env("CRAWLAPI_CONFIG_DIR", home)
            .env("TMPDIR", temp)
            .env("HOME", home)
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(key) = key {
            command.env("CRAWLAPI_API_KEY", key);
        }
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                let parsed = serde_json::from_str::<Value>(&line)
                    .ok()
                    .filter(|value| value["jsonrpc"] == "2.0")
                    .ok_or(line);
                if sender.send(parsed).is_err() {
                    return;
                }
            }
        });
        Mcp {
            child,
            stdin,
            lines,
            id: 0,
        }
    }

    pub fn initialize(&mut self, protocol_version: &str) -> Value {
        let reply = self.request(
            "initialize",
            json!({"protocolVersion": protocol_version, "capabilities": {}, "clientInfo": {"name": "test-agent", "version": "1"}}),
        );
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        reply
    }

    pub fn start(api_url: &str, home: &Path, temp: &Path, key: Option<&str>) -> Mcp {
        let mut mcp = Self::start_raw(api_url, home, temp, key);
        mcp.initialize("2025-06-18");
        mcp
    }

    pub fn send(&mut self, message: &Value) {
        writeln!(self.stdin, "{message}").unwrap();
        self.stdin.flush().unwrap();
    }

    pub fn start_request(&mut self, method: &str, params: Value) -> u64 {
        self.id += 1;
        let id = self.id;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    pub fn answer(&mut self, id: u64) -> Value {
        loop {
            let message = self
                .lines
                .recv_timeout(WAIT)
                .expect("an answer in time")
                .expect("stdout carries only JSON-RPC");
            if message["id"] == id {
                return message;
            }
        }
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.start_request(method, params);
        self.answer(id)
    }

    pub fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let answer = self.request("tools/call", json!({"name": tool, "arguments": arguments}));
        assert!(answer.get("error").is_none(), "a protocol error: {answer}");
        answer["result"].clone()
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
