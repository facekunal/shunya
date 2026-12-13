//! End-to-end tests: the `shunya` binary against a real server.

mod common;

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Ws, hash, head, seed, strings};
use serde_json::Value;
use shunya_server::testing::TestServer;
use sqlx::Connection;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn init_add_edit_commit_then_another_workspace_sees_it() {
    let server = TestServer::start().await;
    seed(
        &server,
        &[
            ("src/a.txt", "a1"),
            ("src/b.txt", "b1"),
            ("src/lib/c.txt", "c1"),
            ("docs/guide.md", "guide"),
        ],
    )
    .await;

    let one = Ws::init(&server.url);
    assert!(one.files().is_empty(), "init downloads nothing");
    one.ok(&["add", "src"]);
    assert_eq!(one.files(), ["src/a.txt", "src/b.txt", "src/lib/c.txt"]);
    assert_eq!(one.read("src/a.txt").as_deref(), Some("a1"));

    let status = one.json(&["status"]);
    assert_eq!(status["base_rev"], 1);
    assert!(strings(&status["added"]).is_empty());

    one.write("src/a.txt", "a2");
    one.write("src/new/d.txt", "d1");
    std::fs::remove_file(one.path("src/b.txt")).unwrap();
    // Outside the tracked paths: ignored.
    one.write("scratch.txt", "not tracked");

    let status = one.json(&["status"]);
    assert_eq!(strings(&status["added"]), ["src/new/d.txt"]);
    assert_eq!(strings(&status["modified"]), ["src/a.txt"]);
    assert_eq!(strings(&status["deleted"]), ["src/b.txt"]);
    let text = one.ok(&["status"]);
    assert!(text.contains("A src/new/d.txt"), "{text}");
    assert!(text.contains("M src/a.txt"), "{text}");
    assert!(text.contains("D src/b.txt"), "{text}");

    let commit = one.json(&["commit", "-m", "edit a, add d, drop b"]);
    assert_eq!(commit["rev"], 2);
    assert_eq!(commit["base_rev"], 2);
    assert_eq!(commit["needs_sync"], false);
    let status = one.json(&["status"]);
    assert_eq!(status["base_rev"], 2);
    assert!(strings(&status["added"]).is_empty());
    assert!(strings(&status["modified"]).is_empty());
    assert!(strings(&status["deleted"]).is_empty());
    assert!(
        one.fails(&["commit", "-m", "again"])
            .contains("nothing to commit")
    );

    let two = Ws::init(&server.url);
    two.ok(&["add", "src"]);
    assert_eq!(two.files(), ["src/a.txt", "src/lib/c.txt", "src/new/d.txt"]);
    assert_eq!(two.read("src/a.txt").as_deref(), Some("a2"));
    assert_eq!(two.read("src/new/d.txt").as_deref(), Some("d1"));

    let log = two.json(&["log", "src/a.txt"]);
    let entries = log["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["rev"], 2);
    assert_eq!(entries[0]["author"], "tester");
    assert_eq!(entries[0]["message"], "edit a, add d, drop b");
    assert_eq!(entries[1]["rev"], 1);
    let text = two.ok(&["log"]);
    assert!(text.contains("r2") && text.contains("r1"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_fetches_files_at_the_workspace_revision() {
    let server = TestServer::start().await;
    seed(&server, &[("src/a.txt", "old"), ("src/b.txt", "b")]).await;
    let ws = Ws::init(&server.url);
    seed(&server, &[("src/a.txt", "new"), ("src/c.txt", "c")]).await;

    ws.ok(&["add", "src/a.txt"]);
    assert_eq!(ws.files(), ["src/a.txt"]);
    assert_eq!(ws.read("src/a.txt").as_deref(), Some("old"));
    ws.ok(&["add", "src"]);
    assert_eq!(ws.files(), ["src/a.txt", "src/b.txt"]);
    // A path that does not exist yet is tracked, ready for new files.
    ws.ok(&["add", "fresh"]);
    ws.write("fresh/x.txt", "x");
    let status = ws.json(&["status"]);
    assert_eq!(strings(&status["added"]), ["fresh/x.txt"]);
    assert_eq!(strings(&status["tracked"]), ["fresh", "src"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_to_different_files_both_commit() {
    let server = TestServer::start().await;
    seed(&server, &[("src/a.txt", "a1"), ("src/b.txt", "b1")]).await;
    let one = Ws::init(&server.url);
    let two = Ws::init(&server.url);
    one.ok(&["add", "src"]);
    two.ok(&["add", "src"]);

    one.write("src/a.txt", "a-from-one");
    two.write("src/b.txt", "b-from-two");
    assert_eq!(one.json(&["commit", "-m", "one"])["rev"], 2);
    // Based on revision 1, with no manual step.
    let commit = two.json(&["commit", "-m", "two"]);
    assert_eq!(commit["rev"], 3);
    assert_eq!(commit["needs_sync"], false);
    // The second workspace moved to revision 3, with the first one's edit.
    assert_eq!(two.read("src/a.txt").as_deref(), Some("a-from-one"));
    assert_eq!(two.read("src/b.txt").as_deref(), Some("b-from-two"));
    assert_eq!(two.json(&["status"])["base_rev"], 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_to_the_same_file_conflict_and_leave_the_workspace_alone() {
    let server = TestServer::start().await;
    seed(&server, &[("src/a.txt", "a1"), ("src/b.txt", "b1")]).await;
    let one = Ws::init(&server.url);
    let two = Ws::init(&server.url);
    one.ok(&["add", "src"]);
    two.ok(&["add", "src"]);

    one.write("src/a.txt", "a-from-one");
    one.ok(&["commit", "-m", "one"]);
    two.write("src/a.txt", "a-from-two");
    two.write("src/b.txt", "b-from-two");

    let output = two.fails(&["commit", "-m", "two"]);
    assert!(output.contains("conflict"), "{output}");
    assert!(
        output.contains("src/a.txt (changed in revision 2)"),
        "{output}"
    );
    assert!(!output.contains("src/b.txt"), "{output}");
    assert_eq!(two.read("src/a.txt").as_deref(), Some("a-from-two"));
    assert_eq!(two.read("src/b.txt").as_deref(), Some("b-from-two"));
    let status = two.json(&["status"]);
    assert_eq!(status["base_rev"], 1);
    assert_eq!(strings(&status["modified"]), ["src/a.txt", "src/b.txt"]);
    assert!(!two.path(".shunya/pending.json").exists());
    assert_eq!(head(&server).await, 2);

    // --json reports the failure too.
    let output = two.run(&["commit", "-m", "two", "--json"]);
    assert!(!output.status.success());
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["ok"], false);
    assert!(value["error"].as_str().unwrap().contains("src/a.txt"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_edits_keep_the_workspace_at_its_revision_after_a_commit() {
    let server = TestServer::start().await;
    seed(&server, &[("src/a.txt", "a1"), ("src/b.txt", "b1")]).await;
    let one = Ws::init(&server.url);
    let two = Ws::init(&server.url);
    one.ok(&["add", "src"]);
    two.ok(&["add", "src"]);

    one.write("src/new.txt", "from one");
    one.ok(&["commit", "-m", "one"]);
    // Something that is not a file stands where revision 2 put src/new.txt.
    std::fs::create_dir(two.path("src/new.txt")).unwrap();
    two.write("src/b.txt", "b-from-two");

    let output = two.ok(&["commit", "-m", "two"]);
    assert!(output.contains("Committed revision 3"), "{output}");
    assert!(output.contains("shunya sync"), "{output}");
    assert_eq!(head(&server).await, 3);
    assert!(two.path("src/new.txt").is_dir(), "nothing was overwritten");
    let status = two.json(&["status"]);
    assert_eq!(status["base_rev"], 1);
    assert_eq!(status["needs_sync"], 3);
    assert!(two.fails(&["commit", "-m", "more"]).contains("shunya sync"));
    assert!(two.fails(&["add", "docs"]).contains("shunya sync"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_never_overwrites_a_local_file() {
    let server = TestServer::start().await;
    seed(&server, &[("src/a.txt", "a1"), ("src/b.txt", "b1")]).await;
    let ws = Ws::init(&server.url);
    ws.write("src/a.txt", "mine");
    let output = ws.fails(&["add", "src"]);
    assert!(output.contains("src/a.txt"), "{output}");
    assert_eq!(ws.read("src/a.txt").as_deref(), Some("mine"));
    assert_eq!(ws.files(), ["src/a.txt"], "nothing was written");
    assert!(strings(&ws.json(&["status"])["tracked"]).is_empty());
    // The same contents are fine.
    ws.write("src/a.txt", "a1");
    ws.ok(&["add", "src"]);
    assert_eq!(ws.files(), ["src/a.txt", "src/b.txt"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failures_exit_non_zero() {
    let server = TestServer::start().await;
    seed(&server, &[("src/a.txt", "a1")]).await;

    let outside = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_shunya"))
        .arg("status")
        .current_dir(outside.path())
        .output()
        .unwrap();
    assert!(!output.status.success());

    let ws = Ws::init(&server.url);
    assert!(ws.fails(&["add", "../elsewhere"]).contains("outside"));
    ws.fails(&["add", "src/../../x"]);
    ws.fails(&["commit", "-m", "nothing"]);
    ws.fails(&["init", &server.url]);

    let unreachable = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_shunya"))
        .args(["init", "http://127.0.0.1:1"])
        .current_dir(unreachable.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
}

/// Locks the head row, so the server's committer waits, until the transaction ends.
async fn lock_head(server: &TestServer) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let pool = sqlx::PgPool::connect(&server.database.url).await.unwrap();
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT rev FROM head FOR UPDATE")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

async fn wait_for_blocked_committer(server: &TestServer) {
    let mut connection = sqlx::PgConnection::connect(&server.database.url)
        .await
        .unwrap();
    for _ in 0..400 {
        let blocked: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND query LIKE '%FROM head FOR UPDATE%'",
        )
        .fetch_optional(&mut connection)
        .await
        .unwrap();
        if blocked.is_some() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the committer never blocked on the head lock");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killing_the_cli_mid_commit_never_creates_two_revisions() {
    let server = TestServer::start().await;
    seed(&server, &[("src/a.txt", "a1")]).await;
    let ws = Ws::init(&server.url);
    ws.ok(&["add", "src"]);
    ws.write("src/a.txt", "a2");

    let tx = lock_head(&server).await;
    let mut child = ws
        .command(&["commit", "-m", "interrupted"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for_blocked_committer(&server).await;
    assert!(ws.path(".shunya/pending.json").exists());
    child.kill().unwrap();
    child.wait().unwrap();
    tx.rollback().await.unwrap();

    // The server got the change before the kill, so it commits it anyway.
    for _ in 0..200 {
        if head(&server).await == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(head(&server).await, 2);
    assert!(ws.path(".shunya/pending.json").exists());

    // The next run resends the same change first, and learns its revision.
    let status = ws.json(&["status"]);
    assert_eq!(status["base_rev"], 2);
    assert!(strings(&status["modified"]).is_empty());
    assert!(!ws.path(".shunya/pending.json").exists());
    assert_eq!(head(&server).await, 2);
    let log = ws.json(&["log"]);
    let messages: Vec<&str> = log["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["message"].as_str().unwrap())
        .collect();
    assert_eq!(messages, ["interrupted", "seed"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_whose_outcome_is_unknown_is_resent_by_the_next_commit() {
    let server = TestServer::start().await;
    seed(&server, &[("src/a.txt", "a1")]).await;
    let ws = Ws::init(&server.url);
    ws.ok(&["add", "src"]);
    ws.write("src/a.txt", "a2");

    let tx = lock_head(&server).await;
    let mut child = ws
        .command(&["commit", "-m", "first"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for_blocked_committer(&server).await;
    child.kill().unwrap();
    child.wait().unwrap();
    tx.rollback().await.unwrap();

    // `commit` with nothing new finishes the earlier commit and reports it.
    let commit = ws.json(&["commit", "-m", "second"]);
    assert_eq!(commit["rev"], 2);
    assert_eq!(head(&server).await, 2);
}

/// A reverse proxy in front of the server that records every request.
async fn recording_proxy(target: String) -> (String, Arc<Mutex<Vec<String>>>) {
    use axum::body::{Body, to_bytes};
    use axum::extract::{Request, State};
    use axum::response::Response;

    type Shared = (String, reqwest::Client, Arc<Mutex<Vec<String>>>);

    async fn forward(State((target, http, log)): State<Shared>, request: Request) -> Response {
        let uri = request
            .uri()
            .path_and_query()
            .map(|p| p.to_string())
            .unwrap_or_default();
        log.lock()
            .unwrap()
            .push(format!("{} {uri}", request.method()));
        let method = request.method().clone();
        let content_type = request.headers().get("content-type").cloned();
        let body = to_bytes(request.into_body(), usize::MAX).await.unwrap();
        let mut outgoing = http.request(method, format!("{target}{uri}")).body(body);
        if let Some(content_type) = content_type {
            outgoing = outgoing.header("content-type", content_type);
        }
        let reply = outgoing.send().await.unwrap();
        let mut response = Response::builder().status(reply.status());
        if let Some(content_type) = reply.headers().get("content-type") {
            response = response.header("content-type", content_type);
        }
        response
            .body(Body::from(reply.bytes().await.unwrap()))
            .unwrap()
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let app = axum::Router::new().fallback(forward).with_state((
        target,
        reqwest::Client::new(),
        log.clone(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, log)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_of_one_directory_requests_nothing_outside_it() {
    let server = TestServer::start().await;
    seed(
        &server,
        &[
            ("src/a.txt", "inside a"),
            ("src/deep/b.txt", "inside b"),
            ("src-old/c.txt", "outside c"),
            ("srcx.txt", "outside d"),
            ("docs/e.md", "outside e"),
        ],
    )
    .await;
    let (proxy, log) = recording_proxy(server.url.clone()).await;
    let ws = Ws::init(&proxy);
    log.lock().unwrap().clear();

    ws.ok(&["add", "src"]);
    assert_eq!(ws.files(), ["src/a.txt", "src/deep/b.txt"]);

    let inside = [hash(b"inside a"), hash(b"inside b")];
    let requests = log.lock().unwrap().clone();
    assert!(!requests.is_empty());
    for request in &requests {
        let allowed = request.starts_with("GET /v1/tree?path=src&")
            || inside
                .iter()
                .any(|h| request == &format!("GET /v1/blobs/{h}"));
        assert!(allowed, "unexpected request: {request}\nall: {requests:?}");
    }
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.starts_with("GET /v1/blobs/"))
            .count(),
        2
    );
}
