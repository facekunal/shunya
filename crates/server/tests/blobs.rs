use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use shunya_api::{MAX_BLOB_SIZE, MissingBlobsResponse};
use shunya_server::testing::TestServer;

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

async fn put(server: &TestServer, hash: &str, bytes: Vec<u8>) -> StatusCode {
    reqwest::Client::new()
        .put(format!("{}/v1/blobs/{hash}", server.url))
        .body(bytes)
        .send()
        .await
        .unwrap()
        .status()
}

async fn get(server: &TestServer, hash: &str) -> (StatusCode, Vec<u8>) {
    let response = reqwest::get(format!("{}/v1/blobs/{hash}", server.url))
        .await
        .unwrap();
    let status = response.status();
    (status, response.bytes().await.unwrap().to_vec())
}

async fn missing(server: &TestServer, hashes: &[String]) -> (StatusCode, serde_json::Value) {
    let response = reqwest::Client::new()
        .post(format!("{}/v1/blobs/missing", server.url))
        .json(&serde_json::json!({ "hashes": hashes }))
        .send()
        .await
        .unwrap();
    let status = response.status();
    (status, response.json().await.unwrap())
}

/// Every file under the data directory, relative to it.
fn files(server: &TestServer) -> Vec<String> {
    fn walk(dir: &std::path::Path, root: &std::path::Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                out.push(path.strip_prefix(root).unwrap().display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(server.data_dir.path(), server.data_dir.path(), &mut out);
    out.sort();
    out
}

#[tokio::test]
async fn round_trip() {
    let server = TestServer::start().await;
    let bytes = b"hello, shunya\n".to_vec();
    let h = hash(&bytes);

    assert_eq!(put(&server, &h, bytes.clone()).await, StatusCode::CREATED);
    assert_eq!(get(&server, &h).await, (StatusCode::OK, bytes));
    assert_eq!(
        files(&server),
        [format!("blobs/{}/{}/{h}", &h[0..2], &h[2..4])]
    );
}

#[tokio::test]
async fn empty_blob_round_trips() {
    let server = TestServer::start().await;
    let h = hash(b"");

    assert_eq!(put(&server, &h, Vec::new()).await, StatusCode::CREATED);
    assert_eq!(get(&server, &h).await, (StatusCode::OK, Vec::new()));
}

#[tokio::test]
async fn unknown_blob_is_404() {
    let server = TestServer::start().await;

    assert_eq!(get(&server, &hash(b"nope")).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn malformed_hash_is_400() {
    let server = TestServer::start().await;
    let upper = hash(b"x").to_uppercase();

    assert_eq!(
        put(&server, &upper, b"x".to_vec()).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(get(&server, "abc").await.0, StatusCode::BAD_REQUEST);
    assert!(files(&server).is_empty());
}

#[tokio::test]
async fn wrong_hash_is_400_and_stores_nothing() {
    let server = TestServer::start().await;
    let h = hash(b"what the client claims");

    let response = reqwest::Client::new()
        .put(format!("{}/v1/blobs/{h}", server.url))
        .body("what it sends")
        .send()
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["error"], "hash_mismatch");
    assert!(files(&server).is_empty(), "{:?}", files(&server));
    assert_eq!(get(&server, &h).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sixteen_mib_is_accepted_and_one_byte_more_is_413() {
    let server = TestServer::start().await;
    let largest = vec![7u8; MAX_BLOB_SIZE];
    let too_large = vec![7u8; MAX_BLOB_SIZE + 1];
    let (largest_hash, too_large_hash) = (hash(&largest), hash(&too_large));

    assert_eq!(
        put(&server, &largest_hash, largest).await,
        StatusCode::CREATED
    );
    assert_eq!(
        put(&server, &too_large_hash, too_large).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(get(&server, &too_large_hash).await.0, StatusCode::NOT_FOUND);
    assert_eq!(files(&server).len(), 1);
}

#[tokio::test]
async fn repeated_upload_is_200() {
    let server = TestServer::start().await;
    let h = hash(b"twice");

    assert_eq!(
        put(&server, &h, b"twice".to_vec()).await,
        StatusCode::CREATED
    );
    assert_eq!(put(&server, &h, b"twice".to_vec()).await, StatusCode::OK);
    assert_eq!(get(&server, &h).await, (StatusCode::OK, b"twice".to_vec()));
}

#[tokio::test]
async fn concurrent_uploads_of_the_same_bytes_store_it_once() {
    let server = TestServer::start().await;
    let bytes = vec![42u8; 1024 * 1024];
    let h = hash(&bytes);

    let uploads = (0..16).map(|_| put(&server, &h, bytes.clone()));
    let statuses = futures::future::join_all(uploads).await;

    let created = statuses
        .iter()
        .filter(|s| **s == StatusCode::CREATED)
        .count();
    let present = statuses.iter().filter(|s| **s == StatusCode::OK).count();
    assert_eq!((created, present), (1, 15), "{statuses:?}");
    assert_eq!(get(&server, &h).await, (StatusCode::OK, bytes));
    assert_eq!(files(&server).len(), 1, "{:?}", files(&server));
}

#[tokio::test]
async fn missing_lists_absent_hashes_once_in_request_order() {
    let server = TestServer::start().await;
    let (a, b, c) = (hash(b"a"), hash(b"b"), hash(b"c"));
    assert_eq!(put(&server, &b, b"b".to_vec()).await, StatusCode::CREATED);

    let (status, body) = missing(&server, &[c.clone(), b.clone(), a.clone(), c.clone()]).await;

    assert_eq!(status, StatusCode::OK);
    let body: MissingBlobsResponse = serde_json::from_value(body).unwrap();
    assert_eq!(body.missing, [c, a]);
}

#[tokio::test]
async fn missing_accepts_10000_hashes_and_rejects_more() {
    let server = TestServer::start().await;
    let hashes: Vec<String> = (0..10_001u32).map(|i| hash(&i.to_le_bytes())).collect();

    let (status, body) = missing(&server, &hashes[..10_000]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["missing"].as_array().unwrap().len(), 10_000);

    let (status, body) = missing(&server, &hashes).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "too_many_hashes");
}

#[tokio::test]
async fn missing_rejects_a_malformed_hash() {
    let server = TestServer::start().await;

    let (status, body) = missing(&server, &["xyz".to_owned()]).await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_hash");
}

#[tokio::test]
async fn blobs_survive_a_restart() {
    let server = TestServer::start().await;
    let h = hash(b"kept");
    assert_eq!(
        put(&server, &h, b"kept".to_vec()).await,
        StatusCode::CREATED
    );

    let restarted = server.start_sibling().await;
    drop(server);

    assert_eq!(
        get(&restarted, &h).await,
        (StatusCode::OK, b"kept".to_vec())
    );
    assert_eq!(put(&restarted, &h, b"kept".to_vec()).await, StatusCode::OK);
}

#[tokio::test]
async fn interrupted_upload_stores_nothing() {
    use tokio::io::AsyncWriteExt;

    let server = TestServer::start().await;
    let bytes = vec![1u8; 100_000];
    let h = hash(&bytes);
    let address = server.url.trim_start_matches("http://");

    let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
    let head = format!(
        "PUT /v1/blobs/{h} HTTP/1.1\r\nHost: {address}\r\nContent-Length: {}\r\n\r\n",
        bytes.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&bytes[..50_000]).await.unwrap();
    stream.shutdown().await.unwrap();
    drop(stream);
    // Give the server time to notice; an upload is never stored before its body is whole.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    assert!(files(&server).is_empty(), "{:?}", files(&server));
    assert_eq!(get(&server, &h).await.0, StatusCode::NOT_FOUND);
}
