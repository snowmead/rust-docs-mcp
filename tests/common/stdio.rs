#![allow(dead_code)]

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

pub(crate) struct StdioClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
}

impl StdioClient {
    pub(crate) fn spawn(cache_dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_rust-docs-mcp"))
            .arg("--cache-dir")
            .arg(cache_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("failed to spawn rust-docs-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin: Some(stdin),
            stdout,
        }
    }

    pub(crate) fn send(&mut self, msg: &Value) {
        send_json(self.stdin.as_mut().unwrap(), msg);
    }

    pub(crate) fn read(&mut self) -> Value {
        read_json_line(&mut self.stdout)
    }

    pub(crate) fn request(&mut self, msg: &Value) -> Value {
        self.send(msg);
        self.read()
    }

    pub(crate) fn shutdown(mut self) {
        self.stdin.take();
        let status = self.child.wait().unwrap();
        assert!(status.success(), "server exited with {status}");
    }
}

pub(crate) fn send_json(stdin: &mut impl Write, msg: &Value) {
    writeln!(stdin, "{}", serde_json::to_string(msg).unwrap()).unwrap();
    stdin.flush().unwrap();
}

pub(crate) fn read_json_line(reader: &mut impl BufRead) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap();
    assert!(n > 0, "unexpected EOF from MCP server");
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("invalid JSON `{line}`: {e}"))
}
