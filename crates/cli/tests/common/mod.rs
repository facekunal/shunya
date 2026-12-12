//! Helpers shared by the CLI's end-to-end tests.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use shunya_server::testing::TestServer;
use tempfile::TempDir;

pub fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Writes `files` (path, content) straight through the API, in one change on head.
pub async fn seed(server: &TestServer, files: &[(&str, &str)]) -> u64 {
    let http = reqwest::Client::new();
    let mut ops = Vec::new();
    for (path, content) in files {
        let h = hash(content.as_bytes());
        let status = http
            .put(format!("{}/v1/blobs/{h}", server.url))
            .body(content.to_string())
            .send()
            .await
            .unwrap()
            .status();
        assert!(status.is_success());
        ops.push(json!({"op": "put", "path": path, "hash": h}));
    }
    let head: Value = http
        .get(format!("{}/v1/head", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let response = http
        .post(format!("{}/v1/changes", server.url))
        .json(&json!({
            "base_rev": head["rev"],
            "idempotency_key": uuid::Uuid::new_v4().to_string(),
            "author": "seed",
            "message": "seed",
            "ops": ops,
        }))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let body: Value = response.json().await.unwrap();
    body["rev"].as_u64().unwrap()
}

pub async fn head(server: &TestServer) -> u64 {
    let body: Value = reqwest::get(format!("{}/v1/head", server.url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    body["rev"].as_u64().unwrap()
}

/// A workspace directory, and the binary run inside it.
pub struct Ws {
    pub dir: TempDir,
}

impl Ws {
    /// `shunya init` against `url` in a new directory.
    pub fn init(url: &str) -> Self {
        let ws = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        ws.ok(&["init", url]);
        ws
    }

    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_shunya"));
        command
            .args(args)
            .current_dir(self.root())
            .env("SHUNYA_AUTHOR", "tester");
        command
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Runs and expects success; returns stdout.
    pub fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            output.status.success(),
            "shunya {args:?} failed\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// Runs and expects failure; returns stdout and stderr together.
    pub fn fails(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(
            !output.status.success(),
            "shunya {args:?} should have failed\nstdout: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    pub fn json(&self, args: &[&str]) -> Value {
        let mut args = args.to_vec();
        args.push("--json");
        let value: Value = serde_json::from_str(&self.ok(&args)).unwrap();
        assert_eq!(value["ok"], true, "{value}");
        value
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.root().join(path)
    }

    pub fn write(&self, path: &str, content: &str) {
        let disk = self.path(path);
        std::fs::create_dir_all(disk.parent().unwrap()).unwrap();
        std::fs::write(disk, content).unwrap();
    }

    pub fn read(&self, path: &str) -> Option<String> {
        std::fs::read_to_string(self.path(path)).ok()
    }

    /// Every file in the workspace outside `.shunya`, sorted.
    pub fn files(&self) -> Vec<String> {
        fn walk(dir: &Path, prefix: &str, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                if prefix.is_empty() && name == ".shunya" {
                    continue;
                }
                let path = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                if entry.file_type().unwrap().is_dir() {
                    walk(&entry.path(), &path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let mut out = Vec::new();
        walk(self.root(), "", &mut out);
        out.sort();
        out
    }
}

pub fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect()
}
