mod common;

use std::collections::BTreeSet;

use common::*;
use reqwest::StatusCode;
use serde_json::{Value, json};
use shunya_server::read::sql;
use shunya_server::testing::TestServer;

async fn tree(server: &TestServer, query: &str) -> (StatusCode, Value) {
    get_json(server, &format!("/v1/tree?{query}")).await
}

fn paths(body: &Value) -> Vec<String> {
    body["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["path"].as_str().unwrap().to_owned())
        .collect()
}

/// r1: a/x=1, b=1, c/y=1; r2: a/x=2; r3: delete c/y; r4: delete b, put b/z=3.
async fn history(server: &TestServer) -> (String, String, String) {
    let v1 = blob(server, "1").await;
    let v2 = blob(server, "2").await;
    let v3 = blob(server, "3").await;
    commit_ok(
        server,
        0,
        vec![put("a/x", &v1), put("b", &v1), put("c/y", &v1)],
    )
    .await;
    commit_ok(server, 1, vec![put("a/x", &v2)]).await;
    commit_ok(server, 2, vec![delete("c/y")]).await;
    commit_ok(server, 3, vec![delete("b"), put("b/z", &v3)]).await;
    (v1, v2, v3)
}

#[tokio::test]
async fn an_empty_repository_has_an_empty_root() {
    let server = TestServer::start().await;

    let (status, body) = tree(&server, "").await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"rev": 0, "entries": []}));
}

#[tokio::test]
async fn old_revisions_read_as_they_were() {
    let server = TestServer::start().await;
    let (v1, v2, v3) = history(&server).await;

    let (_, r1) = tree(&server, "rev=1").await;
    assert_eq!(
        r1,
        json!({"rev": 1, "entries": [
            {"path": "a", "kind": "dir"},
            {"path": "b", "kind": "file", "hash": v1, "size": 1},
            {"path": "c", "kind": "dir"},
        ]})
    );
    assert_eq!(
        tree(&server, "path=a/x&rev=1").await.1["entries"][0]["hash"],
        json!(v1)
    );
    assert_eq!(
        tree(&server, "path=a/x&rev=3").await.1["entries"][0]["hash"],
        json!(v2)
    );

    // c/y was deleted in r3, and c with it.
    assert_eq!(paths(&tree(&server, "path=c&rev=2").await.1), ["c/y"]);
    assert_eq!(tree(&server, "path=c&rev=3").await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        tree(&server, "path=c/y&rev=3").await.0,
        StatusCode::NOT_FOUND
    );

    // b went from a file to a directory in r4.
    assert_eq!(
        tree(&server, "path=b&rev=3").await.1["entries"],
        json!([{"path": "b", "kind": "file", "hash": v1, "size": 1}])
    );
    assert_eq!(
        tree(&server, "path=b&rev=4").await.1["entries"],
        json!([{"path": "b/z", "kind": "file", "hash": v3, "size": 1}])
    );
    let (_, head_root) = tree(&server, "").await;
    assert_eq!(head_root["rev"], 4);
    assert_eq!(paths(&head_root), ["a", "b"]);
}

#[tokio::test]
async fn recursive_listing_covers_everything_below_and_no_sibling() {
    let server = TestServer::start().await;
    write(
        &server,
        &[
            ("src/a", "1"),
            ("src/d/b", "2"),
            ("src-old/c", "3"),
            ("src.txt", "4"),
        ],
    )
    .await;

    assert_eq!(
        paths(&tree(&server, "path=src&recursive=true").await.1),
        ["src/a", "src/d", "src/d/b"]
    );
    assert_eq!(
        paths(&tree(&server, "recursive=true").await.1),
        [
            "src",
            "src-old",
            "src-old/c",
            "src.txt",
            "src/a",
            "src/d",
            "src/d/b"
        ]
    );
}

#[tokio::test]
async fn bad_tree_requests() {
    let server = TestServer::start().await;
    write(&server, &[("a/b", "1")]).await;

    for (query, status, code) in [
        ("rev=2", StatusCode::BAD_REQUEST, "rev_above_head"),
        ("path=nope", StatusCode::NOT_FOUND, "not_found"),
        ("path=a/b/c", StatusCode::NOT_FOUND, "not_found"),
        ("path=../a", StatusCode::BAD_REQUEST, "invalid_path"),
        ("path=a&path=b", StatusCode::BAD_REQUEST, "invalid_query"),
        ("limit=0", StatusCode::BAD_REQUEST, "invalid_query"),
        ("limit=10001", StatusCode::BAD_REQUEST, "invalid_query"),
        ("surprise=1", StatusCode::BAD_REQUEST, "invalid_query"),
        ("cursor=zz", StatusCode::BAD_REQUEST, "invalid_cursor"),
    ] {
        let (actual, body) = tree(&server, query).await;
        assert_eq!(
            (actual, body["error"].as_str()),
            (status, Some(code)),
            "{query}"
        );
    }
}

#[tokio::test]
async fn diff_reports_the_state_at_to_of_each_changed_file() {
    let server = TestServer::start().await;
    let (_, v2, v3) = history(&server).await;

    let (status, body) = get_json(&server, "/v1/diff?from=1&to=4").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({"from": 1, "to": 4, "entries": [
            {"path": "a/x", "hash": v2, "size": 1},
            {"path": "b", "hash": null},
            {"path": "b/z", "hash": v3, "size": 1},
            {"path": "c/y", "hash": null},
        ]})
    );

    // Defaults to head, and the range is (from, to].
    let (_, body) = get_json(&server, "/v1/diff?from=3").await;
    assert_eq!(body["to"], 4);
    assert_eq!(body["entries"].as_array().unwrap().len(), 2);
    let (_, body) = get_json(&server, "/v1/diff?from=2&to=2").await;
    assert_eq!(body["entries"], json!([]));

    // Prefixes: the path itself and below, repeatable.
    let (_, body) = get_json(&server, "/v1/diff?from=0&prefix=b").await;
    assert_eq!(paths(&body), ["b", "b/z"]);
    let (_, body) = get_json(&server, "/v1/diff?from=0&prefix=c&prefix=a/x").await;
    assert_eq!(paths(&body), ["a/x", "c/y"]);
}

#[tokio::test]
async fn a_diff_prefix_never_matches_a_sibling() {
    let server = TestServer::start().await;
    write(
        &server,
        &[
            ("src/a", "1"),
            ("src-old/b", "2"),
            ("src.c", "3"),
            ("src0", "4"),
            ("sr", "5"),
        ],
    )
    .await;
    let (_, body) = get_json(&server, "/v1/diff?from=0&prefix=src").await;
    assert_eq!(paths(&body), ["src/a"]);
}

#[tokio::test]
async fn bad_diff_requests() {
    let server = TestServer::start().await;
    write(&server, &[("a", "1")]).await;

    for query in [
        "",
        "from=2",
        "from=1&to=0",
        "from=0&to=2",
        "from=0&prefix=/x",
    ] {
        let (status, _) = get_json(&server, &format!("/v1/diff?{query}")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
    }
}

#[tokio::test]
async fn log_lists_changes_newest_first() {
    let server = TestServer::start().await;
    history(&server).await;

    let (status, body) = get_json(&server, "/v1/log").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["rev"], 4);
    let entries = body["entries"].as_array().unwrap();
    let revs: Vec<u64> = entries.iter().map(|e| e["rev"].as_u64().unwrap()).collect();
    assert_eq!(revs, [4, 3, 2, 1]);
    assert_eq!(entries[0]["paths"], json!(["b", "b/z"]));
    assert_eq!(entries[0]["author"], "agent-7");
    assert_eq!(entries[0]["message"], "test change");
    assert_eq!(entries[0]["base_rev"], 3);
    let time = entries[0]["time"].as_str().unwrap();
    assert!(time.ends_with('Z') && time.contains('T'), "{time}");
}

#[tokio::test]
async fn log_of_a_path_or_directory() {
    let server = TestServer::start().await;
    history(&server).await;
    let revs = |body: Value| -> Vec<u64> {
        body["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["rev"].as_u64().unwrap())
            .collect()
    };

    assert_eq!(revs(get_json(&server, "/v1/log?path=a/x").await.1), [2, 1]);
    assert_eq!(revs(get_json(&server, "/v1/log?path=a").await.1), [2, 1]);
    // b was a file, then a directory.
    assert_eq!(revs(get_json(&server, "/v1/log?path=b").await.1), [4, 1]);
    assert_eq!(revs(get_json(&server, "/v1/log?path=c").await.1), [3, 1]);
    assert!(revs(get_json(&server, "/v1/log?path=nothing").await.1).is_empty());
    assert_eq!(
        revs(get_json(&server, "/v1/log?path=b&before=4").await.1),
        [1]
    );
}

#[tokio::test]
async fn log_pages_with_before() {
    let server = TestServer::start().await;
    for i in 0..7 {
        write(&server, &[(&format!("f{i}"), "x")]).await;
    }

    let mut seen = Vec::new();
    let mut query = "/v1/log?limit=3".to_owned();
    loop {
        let (status, body) = get_json(&server, &query).await;
        assert_eq!(status, StatusCode::OK);
        for entry in body["entries"].as_array().unwrap() {
            seen.push(entry["rev"].as_u64().unwrap());
        }
        match body["next_before"].as_u64() {
            Some(before) => query = format!("/v1/log?limit=3&before={before}"),
            None => break,
        }
    }
    assert_eq!(seen, [7, 6, 5, 4, 3, 2, 1]);
    assert_eq!(
        get_json(&server, "/v1/log?before=9").await.0,
        StatusCode::BAD_REQUEST
    );
}

/// Reads every page of `first_query`, committing a change between pages.
async fn all_pages(server: &TestServer, endpoint: &str, first_query: &str) -> Vec<Value> {
    let mut entries = Vec::new();
    let mut query = first_query.to_owned();
    let mut n = 0;
    loop {
        let (status, body) = get_json(server, &format!("{endpoint}?{query}")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        entries.extend(body["entries"].as_array().unwrap().iter().cloned());
        let Some(cursor) = body["next_cursor"].as_str() else {
            break;
        };
        // Changes that would shift a naive offset-based page: new files sorting early.
        n += 1;
        write(
            server,
            &[
                (&format!("d/0-new-{n}"), "new"),
                (&format!("0-top-{n}"), "new"),
            ],
        )
        .await;
        query = format!("{first_query}&cursor={cursor}");
    }
    entries
}

#[tokio::test]
async fn pagination_returns_each_entry_once_while_commits_happen() {
    let server = TestServer::start().await;
    let files: Vec<(String, String)> = (0..25)
        .map(|i| (format!("d/f{i:02}"), format!("{i}")))
        .collect();
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let rev = write(&server, &refs).await;
    let expected: Vec<String> = files.iter().map(|f| f.0.clone()).collect();

    let listed = all_pages(&server, "/v1/tree", "path=d&limit=4").await;
    assert_eq!(
        listed
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        expected
    );

    let listed = all_pages(
        &server,
        "/v1/tree",
        &format!("recursive=1&limit=3&rev={rev}"),
    )
    .await;
    let mut all = vec!["d".to_owned()];
    all.extend(expected.iter().cloned());
    assert_eq!(
        listed
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        all
    );

    let listed = all_pages(
        &server,
        "/v1/diff",
        &format!("from=0&to={rev}&prefix=d&limit=5"),
    )
    .await;
    assert_eq!(
        listed
            .iter()
            .map(|e| e["path"].as_str().unwrap())
            .collect::<Vec<_>>(),
        expected
    );

    // A cursor cannot be reused for another query.
    let (_, page) = tree(&server, "path=d&limit=4").await;
    let cursor = page["next_cursor"].as_str().unwrap();
    let (status, body) = tree(&server, &format!("path=d&recursive=1&cursor={cursor}")).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("invalid_cursor"))
    );
}

/// Fills a repository big enough that Postgres would prefer an index anyway, then checks
/// that no read query scans a whole table.
#[tokio::test]
async fn every_read_query_uses_an_index() {
    let server = TestServer::start().await;
    let v = blob(&server, "v").await;
    let w = blob(&server, "w").await;
    let ops = |prefix: &str, hash: &str| -> Vec<Value> {
        (0..10_000)
            .map(|i| put(&format!("{prefix}{}/f{i}", i % 200), hash))
            .collect()
    };
    commit_ok(&server, 0, ops("a", &v)).await;
    commit_ok(&server, 1, ops("b", &v)).await;
    for i in 0..300 {
        commit_ok(
            &server,
            2 + i,
            vec![put(&format!("a{}/f{}", i % 200, i), &w)],
        )
        .await;
    }
    let mut db = db(&server).await;
    sqlx::query("ANALYZE").execute(&mut db).await.unwrap();

    let prefixes = vec!["a7".to_owned(), "b9/f9".to_owned()];
    let queries: Vec<(&str, String, Vec<Param>)> = vec![
        ("entry", sql::ENTRY.into(), vec![t("a7/f7"), i(100)]),
        (
            "children",
            sql::CHILDREN.into(),
            vec![t("a7"), t(""), i(100), i(1001)],
        ),
        (
            "descendants",
            sql::DESCENDANTS.into(),
            vec![t("a7"), t(""), i(100), i(1001)],
        ),
        (
            "all descendants",
            sql::ALL_DESCENDANTS.into(),
            vec![t(""), i(100), i(101)],
        ),
        (
            "diff prefixed",
            sql::diff_prefixed(),
            vec![a(&prefixes), i(250), i(302), t(""), i(1001)],
        ),
        (
            "diff all",
            sql::diff_all(),
            vec![i(250), i(302), t(""), i(1001)],
        ),
        ("log all", sql::log_all(), vec![i(303), i(101)]),
        ("log path", sql::log_path(), vec![t("a7"), i(303), i(101)]),
    ];
    for (name, query, params) in queries {
        let explain = format!("EXPLAIN (FORMAT JSON) {query}");
        let mut q = sqlx::query_scalar::<_, Value>(sqlx::AssertSqlSafe(explain));
        for param in params {
            q = match param {
                Param::Text(s) => q.bind(s),
                Param::Int(n) => q.bind(n),
                Param::Array(v) => q.bind(v),
            };
        }
        let plan = q.fetch_one(&mut db).await.unwrap();
        let scans = seq_scans(&plan);
        assert!(scans.is_empty(), "{name} scans {scans:?}:\n{plan:#}");
    }
}

enum Param {
    Text(String),
    Int(i64),
    Array(Vec<String>),
}
fn t(s: &str) -> Param {
    Param::Text(s.to_owned())
}
fn i(n: i64) -> Param {
    Param::Int(n)
}
fn a(v: &[String]) -> Param {
    Param::Array(v.to_vec())
}

/// The tables a plan reads with a sequential scan.
fn seq_scans(plan: &Value) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let mut stack = vec![plan];
    while let Some(node) = stack.pop() {
        match node {
            Value::Object(map) => {
                if map.get("Node Type") == Some(&json!("Seq Scan")) {
                    found.insert(map["Relation Name"].as_str().unwrap_or("?").to_owned());
                }
                stack.extend(map.values());
            }
            Value::Array(items) => stack.extend(items),
            _ => {}
        }
    }
    found
}
