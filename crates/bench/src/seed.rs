//! Building the repository through the HTTP API, and the checkout being measured.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use futures::StreamExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Distinct file contents. Files share them, so a million files are not a million blobs.
pub const BLOB_POOL: u64 = 1000;
/// Most ops in one change (the server's limit).
const CHUNK: u64 = 10_000;
/// The 100 files a checkout fetches: the first 100 of the repository.
pub const CHECKOUT_DIR: &str = "p000/q00";

/// File `i`: 100 files per directory, 100 directories per top-level directory.
pub fn path(i: u64) -> String {
    format!(
        "p{:03}/q{:02}/f{:02}.txt",
        i / 10_000,
        (i / 100) % 100,
        i % 100
    )
}

pub fn content(j: u64) -> Vec<u8> {
    format!(
        "shunya bench file {j}\n{}",
        "x".repeat((j % 64) as usize * 16)
    )
    .into_bytes()
}

pub fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Clone)]
pub struct Api {
    pub http: reqwest::Client,
    pub url: String,
    /// Hashes of the blob pool, uploaded once.
    pub pool: Arc<Vec<String>>,
}

impl Api {
    pub fn new(http: reqwest::Client, url: &str) -> Self {
        let pool = (0..BLOB_POOL).map(|j| hash(&content(j))).collect();
        Self {
            http,
            url: url.to_owned(),
            pool: Arc::new(pool),
        }
    }

    pub async fn head(&self) -> anyhow::Result<u64> {
        let body: Value = self
            .http
            .get(format!("{}/v1/head", self.url))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        body["rev"].as_u64().context("no rev in /v1/head")
    }

    async fn exists(&self, path: &str) -> anyhow::Result<bool> {
        let response = self
            .http
            .get(format!("{}/v1/tree", self.url))
            .query(&[("path", path)])
            .send()
            .await?;
        match response.status().as_u16() {
            200 => Ok(true),
            404 => Ok(false),
            status => bail!("GET /v1/tree for {path}: {status}"),
        }
    }

    pub async fn upload_pool(&self) -> anyhow::Result<()> {
        let missing: Value = self
            .http
            .post(format!("{}/v1/blobs/missing", self.url))
            .json(&json!({"hashes": *self.pool}))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let missing = missing["missing"].as_array().context("no missing list")?;
        for h in missing {
            let h = h.as_str().context("a hash is not a string")?;
            let j = self
                .pool
                .iter()
                .position(|p| p == h)
                .context("unknown hash")?;
            self.http
                .put(format!("{}/v1/blobs/{h}", self.url))
                .body(content(j as u64))
                .send()
                .await?
                .error_for_status()?;
        }
        Ok(())
    }

    /// Sends a change; `Ok(Some(rev))` if committed, `Ok(None)` on a conflict.
    pub async fn commit(&self, base_rev: u64, ops: Vec<Value>) -> anyhow::Result<Option<u64>> {
        let key = uuid::Uuid::new_v4().to_string();
        let body = json!({
            "base_rev": base_rev, "idempotency_key": key, "author": "bench",
            "message": "bench", "ops": ops,
        });
        // An unknown outcome is retried with the same key.
        for _ in 0..10 {
            let response = self
                .http
                .post(format!("{}/v1/changes", self.url))
                .json(&body)
                .send()
                .await;
            let Ok(response) = response else {
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            };
            match response.status().as_u16() {
                200 => {
                    let body: Value = response.json().await?;
                    return Ok(body["rev"].as_u64());
                }
                409 => return Ok(None),
                503 => tokio::time::sleep(Duration::from_millis(200)).await,
                status => bail!("POST /v1/changes: {status}: {}", response.text().await?),
            }
        }
        bail!("POST /v1/changes: outcome still unknown after 10 tries")
    }

    pub fn put(&self, i: u64) -> Value {
        json!({"op": "put", "path": path(i), "hash": self.pool[(i % BLOB_POOL) as usize]})
    }
}

/// How many of files `0..` exist, by binary search (files are seeded in order).
async fn seeded(api: &Api, limit: u64) -> anyhow::Result<u64> {
    let (mut low, mut high) = (0, limit);
    while low < high {
        let mid = (low + high) / 2;
        if api.exists(&path(mid)).await? {
            low = mid + 1;
        } else {
            high = mid;
        }
    }
    Ok(low)
}

/// Makes sure files `0..count` exist, adding what is missing in changes of 10,000 files.
pub async fn files(api: &Api, count: u64) -> anyhow::Result<()> {
    api.upload_pool().await?;
    let mut have = seeded(api, count).await?;
    if have >= count {
        return Ok(());
    }
    println!("seeding files {have}..{count}");
    let start = Instant::now();
    while have < count {
        let end = (have + CHUNK).min(count);
        let ops = (have..end).map(|i| api.put(i)).collect();
        let head = api.head().await?;
        api.commit(head, ops)
            .await?
            .context("seeding new files conflicted")?;
        have = end;
        if have % 100_000 == 0 || have == count {
            println!(
                "  {have} files after {:.0} s",
                start.elapsed().as_secs_f64()
            );
        }
    }
    Ok(())
}

/// Adds one-file changes until the log holds `target` revisions.
pub async fn revisions(api: &Api, files: u64, target: u64) -> anyhow::Result<()> {
    let head = api.head().await?;
    if head >= target {
        return Ok(());
    }
    println!("seeding revisions {head}..{target}");
    let known = Arc::new(AtomicU64::new(head));
    let start = Instant::now();
    let last_report = Arc::new(AtomicU64::new(0));
    let count = target - head;
    let mut stream = futures::stream::iter(0..count)
        .map(|n| {
            let api = api.clone();
            let known = known.clone();
            async move {
                // Spread over all files, so conflicts are rare.
                let i = (n.wrapping_mul(2_654_435_761) + head) % files;
                loop {
                    let base = known.load(Ordering::Relaxed);
                    if let Some(rev) = api.commit(base, vec![api.put(i)]).await? {
                        known.fetch_max(rev, Ordering::Relaxed);
                        return anyhow::Ok(());
                    }
                }
            }
        })
        .buffer_unordered(256);
    while let Some(result) = stream.next().await {
        result?;
        let now = known.load(Ordering::Relaxed);
        if now / 100_000 > last_report.load(Ordering::Relaxed) {
            last_report.store(now / 100_000, Ordering::Relaxed);
            let rate = (now - head) as f64 / start.elapsed().as_secs_f64();
            println!("  {now} revisions ({rate:.0}/s)");
        }
    }
    Ok(())
}

/// One checkout of [`CHECKOUT_DIR`], as `shunya add` does it: list the directory, then
/// download each file in turn. Returns the listing time and the total time.
pub async fn checkout(api: &Api) -> anyhow::Result<(Duration, Duration)> {
    let start = Instant::now();
    let body: Value = api
        .http
        .get(format!("{}/v1/tree", api.url))
        .query(&[("path", CHECKOUT_DIR), ("recursive", "true")])
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let listing = start.elapsed();
    let entries = body["entries"].as_array().context("no entries")?;
    let files: Vec<&str> = entries
        .iter()
        .filter(|e| e["kind"] == "file")
        .filter_map(|e| e["hash"].as_str())
        .collect();
    if files.len() != 100 || body.get("next_cursor").is_some_and(|c| !c.is_null()) {
        bail!("expected 100 files in {CHECKOUT_DIR}, got {}", files.len());
    }
    for h in files {
        let bytes = api
            .http
            .get(format!("{}/v1/blobs/{h}", api.url))
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        if hash(&bytes) != h {
            bail!("blob {h} came back wrong");
        }
    }
    Ok((listing, start.elapsed()))
}
