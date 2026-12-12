mod common;

use std::collections::BTreeSet;
use std::time::Duration;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};
use shunya_server::testing::TestServer;

/// The files current at head, from the database, as (path, hash).
async fn current_files(server: &TestServer) -> Vec<(String, String)> {
    sqlx::query_as(
        "SELECT path, hash FROM tree_entries
         WHERE valid_to = 9223372036854775807 AND kind = 'file' ORDER BY path",
    )
    .fetch_all(&mut db(server).await)
    .await
    .unwrap()
}

/// The directories current at head.
async fn current_dirs(server: &TestServer) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT path FROM tree_entries
         WHERE valid_to = 9223372036854775807 AND kind = 'dir' ORDER BY path",
    )
    .fetch_all(&mut db(server).await)
    .await
    .unwrap()
}

async fn revisions(server: &TestServer) -> Vec<i64> {
    sqlx::query_scalar("SELECT rev FROM changes ORDER BY rev")
        .fetch_all(&mut db(server).await)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_empty_repository_is_at_revision_0() {
    let server = TestServer::start().await;

    assert_eq!(head(&server).await, 0);
}

#[tokio::test]
async fn puts_and_deletes_commit_in_order() {
    let server = TestServer::start().await;
    let a = blob(&server, "a").await;
    let b = blob(&server, "b").await;

    assert_eq!(
        commit_ok(&server, 0, vec![put("src/a.rs", &a), put("src/b.rs", &b)]).await,
        1
    );
    assert_eq!(
        commit_ok(&server, 1, vec![put("src/a.rs", &b), delete("src/b.rs")]).await,
        2
    );

    assert_eq!(head(&server).await, 2);
    assert_eq!(current_files(&server).await, [("src/a.rs".to_owned(), b)]);
    assert_eq!(current_dirs(&server).await, ["src"]);
    assert_eq!(revisions(&server).await, [1, 2]);
}

#[tokio::test]
async fn the_change_log_keeps_what_was_sent() {
    let server = TestServer::start().await;
    let a = blob(&server, "a").await;
    commit_ok(&server, 0, vec![put("x", &a)]).await;

    let row: (i64, String, String, Value) =
        sqlx::query_as("SELECT base_rev, author, message, ops FROM changes WHERE rev = 1")
            .fetch_one(&mut db(&server).await)
            .await
            .unwrap();

    assert_eq!(row.0, 0);
    assert_eq!((row.1.as_str(), row.2.as_str()), ("agent-7", "test change"));
    assert_eq!(row.3, json!([{"op": "put", "path": "x", "hash": a}]));
}

#[tokio::test]
async fn edits_to_different_files_on_the_same_base_both_merge() {
    let server = TestServer::start().await;
    let v1 = blob(&server, "1").await;
    let v2 = blob(&server, "2").await;
    commit_ok(&server, 0, vec![put("a", &v1), put("b", &v1)]).await;

    assert_eq!(commit_ok(&server, 1, vec![put("a", &v2)]).await, 2);
    assert_eq!(commit_ok(&server, 1, vec![put("b", &v2)]).await, 3);
    // Even a new file whose content "depends" on the other edit merges.
    assert_eq!(commit_ok(&server, 1, vec![put("c", &v2)]).await, 4);
}

#[tokio::test]
async fn a_conflict_is_409_lists_every_conflicting_path_and_applies_nothing() {
    let server = TestServer::start().await;
    let v1 = blob(&server, "1").await;
    let v2 = blob(&server, "2").await;
    commit_ok(
        &server,
        0,
        vec![put("a", &v1), put("b", &v1), put("c", &v1)],
    )
    .await;
    commit_ok(&server, 1, vec![put("a", &v2)]).await;
    commit_ok(&server, 2, vec![delete("b")]).await;

    let (status, body) = commit(
        &server,
        1,
        vec![put("a", &v1), put("b", &v2), put("c", &v2)],
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"], "conflict");
    assert_eq!(body["head_rev"], 3);
    assert_eq!(
        body["conflicts"],
        json!([{"path": "a", "changed_rev": 2}, {"path": "b", "changed_rev": 3}])
    );
    assert_eq!(head(&server).await, 3);
    assert_eq!(
        current_files(&server).await,
        [("a".to_owned(), v2), ("c".to_owned(), v1)]
    );
}

#[tokio::test]
async fn deletes_stay_recorded_for_conflicts() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    commit_ok(&server, 0, vec![put("gone", &v)]).await;
    commit_ok(&server, 1, vec![delete("gone")]).await;

    // Re-creating the file from an old base conflicts with the delete.
    let (status, body) = commit(&server, 1, vec![put("gone", &v)]).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(
        body["conflicts"],
        json!([{"path": "gone", "changed_rev": 2}])
    );

    // From the current base it merges.
    assert_eq!(commit_ok(&server, 2, vec![put("gone", &v)]).await, 3);
}

#[tokio::test]
async fn deleting_a_path_absent_at_base_but_created_later_is_409() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    commit_ok(&server, 0, vec![put("other", &v)]).await;
    commit_ok(&server, 1, vec![put("late", &v)]).await;

    let (status, body) = commit(&server, 1, vec![delete("late")]).await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["conflicts"],
        json!([{"path": "late", "changed_rev": 2}])
    );
}

#[tokio::test]
async fn deleting_a_file_that_never_existed_is_400() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    commit_ok(&server, 0, vec![put("dir/file", &v)]).await;

    for path in ["nothing", "dir"] {
        let (status, body) = commit(&server, 1, vec![delete(path)]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        assert_eq!(body["error"], "delete_of_missing_file");
        assert_eq!(body["paths"], json!([path]));
    }
    assert_eq!(head(&server).await, 1);
}

#[tokio::test]
async fn base_rev_above_head_is_400() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;

    let (status, body) = commit(&server, 1, vec![put("a", &v)]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "base_rev_above_head");

    let (status, body) = commit(&server, u64::MAX, vec![put("a", &v)]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "base_rev_above_head");
}

#[tokio::test]
async fn a_blob_that_was_not_uploaded_is_400_listing_the_hashes() {
    let server = TestServer::start().await;
    let uploaded = blob(&server, "here").await;
    let (x, y) = (hash(b"x"), hash(b"y"));

    let (status, body) = commit(
        &server,
        0,
        vec![
            put("a", &uploaded),
            put("b", &y),
            put("c", &x),
            put("d", &x),
        ],
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "blob_not_uploaded");
    let mut expected = vec![x, y];
    expected.sort();
    assert_eq!(body["hashes"], json!(expected));
}

#[tokio::test]
async fn invalid_paths_are_400() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    let long_segment = "s".repeat(256);
    let long_path = vec!["p".repeat(255); 17].join("/");

    for path in [
        "",
        "/abs",
        "trailing/",
        "a//b",
        ".",
        "a/./b",
        "..",
        "a/../b",
        ".shunya",
        "a/.shunya/b",
        "back\\slash",
        "tab\there",
        "nul\0",
        &long_segment,
        &long_path,
    ] {
        let (status, body) = commit(&server, 0, vec![put(path, &v)]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path:?}");
        assert_eq!(body["error"], "invalid_path", "{path:?}");
        let (status, _) = commit(&server, 0, vec![delete(path)]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path:?}");
    }
    assert_eq!(head(&server).await, 0);
}

#[tokio::test]
async fn malformed_requests_are_400() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;

    let cases: Vec<(Value, &str)> = vec![
        (change(0, vec![]), "empty_change"),
        (change(0, vec![put("a", &v), delete("a")]), "duplicate_path"),
        (
            change(0, vec![put("a", &v), put("a/b", &v)]),
            "path_collision",
        ),
        (change(0, vec![put("a", "not-a-hash")]), "invalid_hash"),
        (
            json!({"base_rev": 0, "idempotency_key": "nope", "author": "x", "message": "m",
                   "ops": [put("a", &v)]}),
            "invalid_idempotency_key",
        ),
        (
            json!({"base_rev": 0, "idempotency_key": key(), "author": "x\u{0}", "message": "m",
                   "ops": [put("a", &v)]}),
            "invalid_text",
        ),
        (json!({"base_rev": 0}), "invalid_json"),
        (
            json!({"base_rev": -1, "idempotency_key": key(), "author": "x", "message": "m",
                   "ops": [put("a", &v)]}),
            "invalid_json",
        ),
        (
            json!({"base_rev": 0, "idempotency_key": key(), "author": "x", "message": "m",
                   "ops": [{"op": "rename", "path": "a"}]}),
            "invalid_json",
        ),
    ];
    for (body, code) in cases {
        let (status, reply) = send(&server, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {reply}");
        assert_eq!(reply["error"], code, "{body}");
    }
    assert_eq!(head(&server).await, 0);
}

#[tokio::test]
async fn at_most_10000_ops() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    let ops = |n: usize| {
        (0..n)
            .map(|i| put(&format!("d{}/f{i}", i % 100), &v))
            .collect()
    };

    let (status, body) = commit(&server, 0, ops(10_001)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "too_many_ops");

    assert_eq!(commit_ok(&server, 0, ops(10_000)).await, 1);
    assert_eq!(current_files(&server).await.len(), 10_000);
    assert_eq!(current_dirs(&server).await.len(), 100);
}

#[tokio::test]
async fn history_independent_errors_come_before_idempotency_and_conflicts() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    let w = blob(&server, "w").await;
    let first = change(0, vec![put("a", &v)]);
    send(&server, &first).await;
    commit_ok(&server, 1, vec![put("a", &w)]).await;

    // Same key as a committed change, and conflicting, but with an invalid path: 400.
    let mut bad = first.clone();
    bad["ops"] = json!([put("a", &v), put("../x", &v)]);
    let (status, body) = send(&server, &bad).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_path"))
    );

    // Same key, different body, conflicting: the key decides first, 422.
    let mut reused = first.clone();
    reused["message"] = json!("something else");
    let (status, body) = send(&server, &reused).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"], "idempotency_key_reused");

    // A new key that conflicts and deletes a missing file: the conflict decides first.
    let (status, body) = commit(&server, 0, vec![put("a", &w), delete("missing")]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

#[tokio::test]
async fn retrying_with_the_same_key_and_body_returns_the_original_revision() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    let request = change(0, vec![put("a", &v)]);

    let (status, body) = send(&server, &request).await;
    assert_eq!((status, body["rev"].as_u64()), (StatusCode::OK, Some(1)));
    commit_ok(&server, 1, vec![put("b", &v)]).await;

    // The original is now outdated, but a retry still reports its revision.
    let (status, body) = send(&server, &request).await;
    assert_eq!((status, body["rev"].as_u64()), (StatusCode::OK, Some(1)));
    assert_eq!(head(&server).await, 2);

    // Keys are compared as UUIDs, so case does not matter.
    let mut upper = request.clone();
    upper["idempotency_key"] = json!(request["idempotency_key"].as_str().unwrap().to_uppercase());
    let (status, body) = send(&server, &upper).await;
    assert_eq!((status, body["rev"].as_u64()), (StatusCode::OK, Some(1)));
}

#[tokio::test]
async fn rejected_changes_are_not_stored_under_their_key() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    let w = blob(&server, "w").await;
    commit_ok(&server, 0, vec![put("a", &v)]).await;
    commit_ok(&server, 1, vec![put("a", &w)]).await;

    let mut request = change(1, vec![put("a", &v)]);
    assert_eq!(send(&server, &request).await.0, StatusCode::CONFLICT);

    // The client rebases and resends under the same key: not a reuse.
    request["base_rev"] = json!(2);
    let (status, body) = send(&server, &request).await;
    assert_eq!((status, body["rev"].as_u64()), (StatusCode::OK, Some(3)));
}

#[tokio::test]
async fn a_path_cannot_be_both_a_file_and_a_directory() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    commit_ok(
        &server,
        0,
        vec![put("file", &v), put("dir/x", &v), put("dir/sub/y", &v)],
    )
    .await;

    // A file below an existing file.
    let (status, body) = commit(&server, 1, vec![put("file/child", &v)]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["conflicts"],
        json!([{"path": "file", "changed_rev": 1}])
    );

    // A file where a directory with files exists, even if some of them are deleted.
    let (status, body) = commit(&server, 1, vec![delete("dir/x"), put("dir", &v)]).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["conflicts"],
        json!([{"path": "dir/sub/y", "changed_rev": 1}])
    );
    assert_eq!(head(&server).await, 1);

    // Deleting first makes room: deletes apply before puts.
    assert_eq!(
        commit_ok(&server, 1, vec![delete("file"), put("file/child", &v)]).await,
        2
    );
    assert_eq!(
        commit_ok(
            &server,
            2,
            vec![delete("dir/x"), delete("dir/sub/y"), put("dir", &v)]
        )
        .await,
        3
    );

    let files: Vec<String> = current_files(&server)
        .await
        .into_iter()
        .map(|f| f.0)
        .collect();
    assert_eq!(files, ["dir", "file/child"]);
    assert_eq!(current_dirs(&server).await, ["file"]);
}

#[tokio::test]
async fn a_collision_with_a_file_created_after_base_is_409() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    commit_ok(&server, 0, vec![put("seed", &v)]).await;
    commit_ok(&server, 1, vec![put("a", &v)]).await;

    // `a/b` itself never changed, but `a` became a file after base 1.
    let (status, body) = commit(&server, 1, vec![put("a/b", &v)]).await;

    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["conflicts"], json!([{"path": "a", "changed_rev": 2}]));
}

#[tokio::test]
async fn directories_disappear_with_their_last_file() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    commit_ok(&server, 0, vec![put("a/b/c/f", &v), put("a/g", &v)]).await;
    assert_eq!(current_dirs(&server).await, ["a", "a/b", "a/b/c"]);

    commit_ok(&server, 1, vec![delete("a/b/c/f")]).await;
    assert_eq!(current_dirs(&server).await, ["a"]);

    // Moving a file within a directory keeps the directory without a new version.
    commit_ok(&server, 2, vec![delete("a/g"), put("a/h", &v)]).await;
    let versions: i64 = sqlx::query_scalar("SELECT count(*) FROM tree_entries WHERE path = 'a'")
        .fetch_one(&mut db(&server).await)
        .await
        .unwrap();
    assert_eq!(versions, 1);

    commit_ok(&server, 3, vec![delete("a/h")]).await;
    assert!(current_dirs(&server).await.is_empty());
    assert!(current_files(&server).await.is_empty());
}

#[tokio::test]
async fn many_concurrent_clients_on_different_files_all_commit_without_gaps() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;

    let results = futures::future::join_all(
        (0..100).map(|i| commit(&server, 0, vec![put(&format!("f/{i}"), &v)])),
    )
    .await;

    let revs: BTreeSet<u64> = results
        .iter()
        .map(|(status, body)| {
            assert_eq!(*status, StatusCode::OK, "{body}");
            body["rev"].as_u64().unwrap()
        })
        .collect();
    assert_eq!(revs, (1..=100).collect());
    assert_eq!(head(&server).await, 100);
    assert_eq!(revisions(&server).await, (1..=100).collect::<Vec<_>>());
}

#[tokio::test]
async fn many_concurrent_changes_to_one_file_on_the_same_base_commit_exactly_once() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    commit_ok(&server, 0, vec![put("hot", &v)]).await;
    let mut contents = Vec::new();
    for i in 0..50 {
        contents.push(blob(&server, &format!("edit {i}")).await);
    }

    let results = futures::future::join_all(
        contents
            .iter()
            .map(|h| commit(&server, 1, vec![put("hot", h)])),
    )
    .await;

    let ok = results.iter().filter(|r| r.0 == StatusCode::OK).count();
    let conflicts = results
        .iter()
        .filter(|r| r.0 == StatusCode::CONFLICT)
        .count();
    assert_eq!((ok, conflicts), (1, 49));
    assert_eq!(head(&server).await, 2);
}

#[tokio::test]
async fn two_server_processes_on_one_database_keep_order_and_safety() {
    let a = TestServer::start().await;
    let b = a.start_sibling().await;
    let v = blob(&a, "v").await;
    commit_ok(&a, 0, vec![put("hot", &v)]).await;

    // Different files through both processes: all commit, no gaps.
    let different = futures::future::join_all((0..60).map(|i| {
        let server = if i % 2 == 0 { &a } else { &b };
        commit(server, 1, vec![put(&format!("cold/{i}"), &v)])
    }))
    .await;
    assert!(different.iter().all(|r| r.0 == StatusCode::OK));

    // One file through both processes: exactly one commits.
    let w = blob(&a, "w").await;
    let same = futures::future::join_all((0..20).map(|i| {
        let server = if i % 2 == 0 { &a } else { &b };
        commit(server, 61, vec![put("hot", &w)])
    }))
    .await;
    assert_eq!(same.iter().filter(|r| r.0 == StatusCode::OK).count(), 1);

    // The same key through both processes at once: one revision.
    let request = change(62, vec![put("once", &v)]);
    let retries = futures::future::join_all(
        (0..20).map(|i| send(if i % 2 == 0 { &a } else { &b }, &request)),
    )
    .await;
    let revs: BTreeSet<u64> = retries
        .iter()
        .map(|(status, body)| {
            assert_eq!(*status, StatusCode::OK, "{body}");
            body["rev"].as_u64().unwrap()
        })
        .collect();
    assert_eq!(revs, BTreeSet::from([63]));

    assert_eq!(revisions(&a).await, (1..=63).collect::<Vec<_>>());
    assert_eq!(head(&b).await, 63);
}

#[tokio::test]
async fn retrying_a_committed_change_concurrently_or_after_a_restart_adds_no_revision() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    let request = change(0, vec![put("a", &v)]);

    let results = futures::future::join_all((0..20).map(|_| send(&server, &request))).await;
    assert!(
        results
            .iter()
            .all(|r| r.0 == StatusCode::OK && r.1["rev"] == 1),
        "{results:?}"
    );

    let restarted = server.start_sibling().await;
    drop(server);
    let (status, body) = send(&restarted, &request).await;
    assert_eq!((status, body["rev"].as_u64()), (StatusCode::OK, Some(1)));
    assert_eq!(revisions(&restarted).await, [1]);
}

/// Holds the `head` row lock from outside the server, stalling its committer.
async fn lock_head(server: &TestServer) -> sqlx::Transaction<'static, sqlx::Postgres> {
    use sqlx::Connection;
    let connection = Box::leak(Box::new(db(server).await));
    let mut tx = connection.begin().await.unwrap();
    sqlx::query("SELECT rev FROM head FOR UPDATE")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// Waits until a committer is blocked on the `head` lock, and returns its backend pid.
async fn blocked_committer(server: &TestServer) -> i32 {
    let mut connection = db(server).await;
    for _ in 0..200 {
        let pid: Option<i32> = sqlx::query_scalar(
            "SELECT pid FROM pg_stat_activity
             WHERE datname = current_database() AND wait_event_type = 'Lock'
               AND query LIKE '%FROM head FOR UPDATE%'",
        )
        .fetch_optional(&mut connection)
        .await
        .unwrap();
        if let Some(pid) = pid {
            return pid;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the committer never blocked on the head lock");
}

#[tokio::test]
async fn a_full_queue_is_503_and_the_client_can_retry() {
    let server = TestServer::start_with(|config| config.commit_queue_capacity = 2).await;
    let v = blob(&server, "v").await;
    let lock = lock_head(&server).await;

    // The committer takes the first change and waits for the lock; two more fill the queue.
    let first = tokio::spawn(send_owned(
        server.url.clone(),
        change(0, vec![put("q/0", &v)]),
    ));
    blocked_committer(&server).await;
    let queued: Vec<_> = (1..=2)
        .map(|i| {
            tokio::spawn(send_owned(
                server.url.clone(),
                change(0, vec![put(&format!("q/{i}"), &v)]),
            ))
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let refused = change(0, vec![put("q/3", &v)]);
    let (status, body) = send(&server, &refused).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "queue_full");

    lock.rollback().await.unwrap();
    assert_eq!(first.await.unwrap().0, StatusCode::OK);
    for task in queued {
        assert_eq!(task.await.unwrap().0, StatusCode::OK);
    }
    let (status, body) = send(&server, &refused).await;
    assert_eq!((status, body["rev"].as_u64()), (StatusCode::OK, Some(4)));
}

#[tokio::test]
async fn an_unknown_outcome_is_503_and_a_retry_commits_once() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    let lock = lock_head(&server).await;
    let request = change(0, vec![put("a", &v)]);

    let pending = tokio::spawn(send_owned(server.url.clone(), request.clone()));
    let pid = blocked_committer(&server).await;
    // The committer's connection dies mid-transaction.
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&mut db(&server).await)
        .await
        .unwrap();
    let (status, body) = pending.await.unwrap();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "outcome_unknown");

    lock.rollback().await.unwrap();
    let (status, body) = send(&server, &request).await;
    assert_eq!((status, body["rev"].as_u64()), (StatusCode::OK, Some(1)));
    let (status, body) = send(&server, &request).await;
    assert_eq!((status, body["rev"].as_u64()), (StatusCode::OK, Some(1)));
    assert_eq!(revisions(&server).await, [1]);
}

async fn send_owned(url: String, body: Value) -> (StatusCode, Value) {
    let response = reqwest::Client::new()
        .post(format!("{url}/v1/changes"))
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap_or(Value::Null))
}
