//! Helpers shared by the integration tests.
#![allow(dead_code)]

use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use shunya_server::testing::TestServer;

pub fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn key() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Uploads `content` and returns its hash.
pub async fn blob(server: &TestServer, content: &str) -> String {
    let h = hash(content.as_bytes());
    let status = reqwest::Client::new()
        .put(format!("{}/v1/blobs/{h}", server.url))
        .body(content.to_owned())
        .send()
        .await
        .unwrap()
        .status();
    assert!(status.is_success(), "upload: {status}");
    h
}

pub fn put(path: &str, hash: &str) -> Value {
    json!({"op": "put", "path": path, "hash": hash})
}

pub fn delete(path: &str) -> Value {
    json!({"op": "delete", "path": path})
}

/// Sends a change body as is.
pub async fn send(server: &TestServer, body: &Value) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .post(format!("{}/v1/changes", server.url))
        .json(body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

pub fn change(base_rev: u64, ops: Vec<Value>) -> Value {
    json!({
        "base_rev": base_rev,
        "idempotency_key": key(),
        "author": "agent-7",
        "message": "test change",
        "ops": ops,
    })
}

/// Commits `ops` on `base_rev` with a fresh key.
pub async fn commit(server: &TestServer, base_rev: u64, ops: Vec<Value>) -> (StatusCode, Value) {
    send(server, &change(base_rev, ops)).await
}

/// Commits `ops` and expects success; returns the new revision.
pub async fn commit_ok(server: &TestServer, base_rev: u64, ops: Vec<Value>) -> u64 {
    let (status, body) = commit(server, base_rev, ops).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["rev"].as_u64().unwrap()
}

/// Writes `files` (path, content) in one change on head, uploading their contents.
pub async fn write(server: &TestServer, files: &[(&str, &str)]) -> u64 {
    let mut ops = Vec::new();
    for (path, content) in files {
        ops.push(put(path, &blob(server, content).await));
    }
    commit_ok(server, head(server).await, ops).await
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

pub async fn get_json(server: &TestServer, path_and_query: &str) -> (StatusCode, Value) {
    let response = reqwest::get(format!("{}{path_and_query}", server.url))
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}

pub async fn db(server: &TestServer) -> sqlx::PgConnection {
    use sqlx::Connection;
    sqlx::PgConnection::connect(&server.database.url)
        .await
        .unwrap()
}
