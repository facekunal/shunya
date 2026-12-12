//! Crash and concurrency harness: no acknowledged change is ever lost.
//!
//! Many writers commit overlapping changes through two `shunya-server` processes on
//! one database, while the harness kills a server with SIGKILL or Postgres with
//! `docker compose kill`, at random moments, and restarts it. Writers retry every
//! unknown outcome with the same idempotency key and log each acknowledgement and
//! conflict. Afterwards the database and the content store are checked against the log.
//!
//! It kills the shared Postgres, so run it on its own:
//!
//! ```sh
//! docker compose up -d --wait
//! cargo test -p shunya-server --test crash -- --ignored --nocapture
//! ```
//!
//! | Variable | Meaning | Default |
//! |---|---|---|
//! | `SHUNYA_CRASH_CYCLES` | Kill-and-restart cycles | 20 |
//! | `SHUNYA_CRASH_SEED` | Random seed (printed at the start of every run) | from the clock |
//! | `SHUNYA_CRASH_WRITERS` | Concurrent writers | 24 |
//! | `SHUNYA_CRASH_PG_KILL` | Shell command that kills Postgres | `docker compose kill postgres` |
//! | `SHUNYA_CRASH_PG_START` | Shell command that starts it and waits until it is ready | `docker compose up -d --wait` |
//! | `SHUNYA_TEST_DATABASE_URL` | Postgres to create the test database in | the `docker-compose.yml` one |

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, Executor};

const DEFAULT_ADMIN_URL: &str = "postgres://shunya:shunya@127.0.0.1:54329/shunya";
const CURRENT: i64 = i64::MAX;
/// How long anything may take to come back after a restart.
const RECOVERY: Duration = Duration::from_secs(60);

/// A small deterministic generator (SplitMix64), so a run can be repeated from its seed.
#[derive(Clone)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

fn env_or<T: FromStr>(name: &str, default: T) -> T {
    match std::env::var(name) {
        Ok(value) => value
            .parse()
            .unwrap_or_else(|_| panic!("{name}={value} is not valid")),
        Err(_) => default,
    }
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn shell(command: &str) {
    let output = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(workspace_root())
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("cannot run `{command}`: {error}"));
    assert!(
        output.status.success(),
        "`{command}` failed: {}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------------------
// Processes under test

/// One `shunya-server` process, restartable on the same port.
struct ServerProcess {
    listen: String,
    database_url: String,
    data_dir: PathBuf,
    log: PathBuf,
    child: Option<Child>,
}

impl ServerProcess {
    fn new(database_url: &str, data_dir: &Path, log: PathBuf) -> Self {
        // Take a free port and keep it across restarts.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        Self {
            listen: format!("127.0.0.1:{port}"),
            database_url: database_url.to_owned(),
            data_dir: data_dir.to_owned(),
            log,
            child: None,
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.listen)
    }

    fn spawn(&mut self) {
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_shunya-server"))
            .env("SHUNYA_DATABASE_URL", &self.database_url)
            .env("SHUNYA_DATA_DIR", &self.data_dir)
            .env("SHUNYA_LISTEN", &self.listen)
            .env("RUST_LOG", "warn")
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .expect("start shunya-server");
        self.child = Some(child);
    }

    /// Starts the process and waits until it answers its health check. A start can fail
    /// while Postgres is still coming up, so it is retried.
    async fn start(&mut self, http: &reqwest::Client) {
        let deadline = Instant::now() + RECOVERY;
        loop {
            if self.child.is_none() {
                self.spawn();
            }
            let exited = self.child.as_mut().unwrap().try_wait().unwrap().is_some();
            if exited {
                self.child = None;
            } else if let Ok(response) = http.get(format!("{}/healthz", self.url())).send().await
                && response.status() == StatusCode::OK
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "server did not come back; see {}",
                self.log.display()
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// SIGKILL: no shutdown code runs.
    fn kill(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ServerProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The run's own database, dropped at the end.
struct Database {
    url: String,
    name: String,
    admin: PgConnectOptions,
}

impl Database {
    async fn create() -> Self {
        let admin_url = std::env::var("SHUNYA_TEST_DATABASE_URL")
            .unwrap_or_else(|_| DEFAULT_ADMIN_URL.to_owned());
        let admin = PgConnectOptions::from_str(&admin_url).unwrap();
        let name = format!("shunya_crash_{}", uuid::Uuid::new_v4().simple());
        let mut connection = admin
            .connect()
            .await
            .expect("connect to Postgres; is it up? (docker compose up -d --wait)");
        connection
            .execute(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .await
            .unwrap();
        let url = admin.clone().database(&name).to_url_lossy().to_string();
        Self { url, name, admin }
    }

    async fn connect(&self) -> PgConnection {
        let deadline = Instant::now() + RECOVERY;
        loop {
            match PgConnection::connect(&self.url).await {
                Ok(connection) => return connection,
                Err(error) if Instant::now() > deadline => panic!("database is gone: {error}"),
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    }

    async fn drop_database(&self) {
        if let Ok(mut connection) = self.admin.connect().await {
            let sql = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
            let _ = connection.execute(AssertSqlSafe(sql)).await;
        }
    }
}

// ---------------------------------------------------------------------------------------
// Writers

/// Paths writers choose from. Several writers share each one, and `z` / `z/1.txt`,
/// `m/n` / `m/n/o.txt` let a file and a directory compete for the same name.
fn path_pool() -> Vec<String> {
    let mut paths = Vec::new();
    for dir in ["a", "b", "c/d"] {
        for file in 0..6 {
            paths.push(format!("{dir}/{file}.txt"));
        }
    }
    paths.extend(["top.txt", "z", "z/1.txt", "z/2.txt", "m/n", "m/n/o.txt"].map(String::from));
    paths
}

/// What the server finally said about one change.
#[derive(Debug, Clone)]
enum Answer {
    Committed(u64),
    Conflict(Vec<String>),
    /// 400 or 422, with its error code.
    Rejected(String),
}

#[derive(Debug, Clone)]
struct Sent {
    key: String,
    base_rev: u64,
    ops: Vec<Value>,
    answer: Answer,
    /// How many attempts it took, unknown outcomes included.
    attempts: u32,
}

#[derive(Default)]
struct Log {
    sent: Vec<Sent>,
    unknown_outcomes: u64,
}

struct Writer {
    id: usize,
    rng: Rng,
    http: reqwest::Client,
    servers: Vec<String>,
    paths: Vec<String>,
    log: Arc<Mutex<Log>>,
    stop: Arc<AtomicBool>,
}

impl Writer {
    fn server(&mut self) -> String {
        let i = self.rng.below(self.servers.len() as u64) as usize;
        self.servers[i].clone()
    }

    async fn backoff(&mut self) {
        tokio::time::sleep(Duration::from_millis(20 + self.rng.below(80))).await;
    }

    async fn head(&mut self) -> u64 {
        loop {
            let url = format!("{}/v1/head", self.server());
            if let Ok(response) = self.http.get(url).send().await
                && response.status() == StatusCode::OK
                && let Ok(body) = response.json::<Value>().await
            {
                return body["rev"].as_u64().unwrap();
            }
            self.backoff().await;
        }
    }

    async fn upload(&mut self, bytes: Vec<u8>) -> String {
        let h = hash(&bytes);
        loop {
            let url = format!("{}/v1/blobs/{h}", self.server());
            if let Ok(response) = self.http.put(url).body(bytes.clone()).send().await
                && response.status().is_success()
            {
                return h;
            }
            self.backoff().await;
        }
    }

    async fn run(mut self) {
        let mut seq = 0u64;
        while !self.stop.load(Ordering::Relaxed) {
            seq += 1;
            let base_rev = self.head().await;
            let count = 1 + self.rng.below(3);
            let mut chosen = BTreeSet::new();
            for _ in 0..count {
                let i = self.rng.below(self.paths.len() as u64) as usize;
                chosen.insert(self.paths[i].clone());
            }
            let mut ops = Vec::new();
            for path in chosen {
                if self.rng.chance(20) {
                    ops.push(json!({"op": "delete", "path": path}));
                } else {
                    let content = format!("writer {} change {seq} {path}", self.id);
                    let h = self.upload(content.into_bytes()).await;
                    ops.push(json!({"op": "put", "path": path, "hash": h}));
                }
            }
            let key = uuid::Uuid::new_v4().to_string();
            let body = json!({
                "base_rev": base_rev,
                "idempotency_key": key,
                "author": format!("writer-{}", self.id),
                "message": format!("change {seq}"),
                "ops": ops,
            });
            // Retry with the same key until the outcome is known, even after stop.
            let mut attempts = 0;
            let answer = loop {
                attempts += 1;
                let url = format!("{}/v1/changes", self.server());
                let reply = match self.http.post(url).json(&body).send().await {
                    Ok(response) => {
                        let status = response.status();
                        response.json::<Value>().await.ok().map(|b| (status, b))
                    }
                    Err(_) => None,
                };
                match reply {
                    Some((StatusCode::OK, body)) => {
                        break Answer::Committed(body["rev"].as_u64().unwrap());
                    }
                    Some((StatusCode::CONFLICT, body)) => {
                        let paths = body["conflicts"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|c| c["path"].as_str().unwrap().to_owned())
                            .collect();
                        break Answer::Conflict(paths);
                    }
                    Some((status, body))
                        if status == StatusCode::BAD_REQUEST
                            || status == StatusCode::UNPROCESSABLE_ENTITY =>
                    {
                        break Answer::Rejected(body["error"].as_str().unwrap_or("").to_owned());
                    }
                    // 503, 500, a broken connection or a timeout: unknown.
                    _ => {
                        self.log.lock().unwrap().unknown_outcomes += 1;
                        self.backoff().await;
                    }
                }
            };
            self.log.lock().unwrap().sent.push(Sent {
                key,
                base_rev,
                ops,
                answer,
                attempts,
            });
        }
    }
}

// ---------------------------------------------------------------------------------------
// The run

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "kills Postgres; run alone with --ignored (see the file's header)"]
async fn no_acknowledged_change_is_ever_lost() {
    let seed: u64 = env_or(
        "SHUNYA_CRASH_SEED",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64,
    );
    let cycles: u32 = env_or("SHUNYA_CRASH_CYCLES", 20);
    let writers: usize = env_or("SHUNYA_CRASH_WRITERS", 24);
    let pg_kill =
        std::env::var("SHUNYA_CRASH_PG_KILL").unwrap_or("docker compose kill postgres".into());
    let pg_start =
        std::env::var("SHUNYA_CRASH_PG_START").unwrap_or("docker compose up -d --wait".into());
    eprintln!(
        "crash harness: SHUNYA_CRASH_SEED={seed} SHUNYA_CRASH_CYCLES={cycles} \
         SHUNYA_CRASH_WRITERS={writers}"
    );
    let mut rng = Rng(seed);

    let database = Database::create().await;
    let work = tempfile::tempdir().unwrap();
    let data_dir = work.path().join("data");
    let mut servers: Vec<ServerProcess> = (0..2)
        .map(|i| {
            ServerProcess::new(
                &database.url,
                &data_dir,
                work.path().join(format!("server-{i}.log")),
            )
        })
        .collect();
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(1))
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    for server in &mut servers {
        server.start(&http).await;
    }

    let log = Arc::new(Mutex::new(Log::default()));
    let stop = Arc::new(AtomicBool::new(false));
    let urls: Vec<String> = servers.iter().map(ServerProcess::url).collect();
    let mut tasks = Vec::new();
    for id in 0..writers {
        let writer = Writer {
            id,
            rng: Rng(rng.next()),
            http: http.clone(),
            servers: urls.clone(),
            paths: path_pool(),
            log: log.clone(),
            stop: stop.clone(),
        };
        tasks.push(tokio::spawn(writer.run()));
    }

    let mut server_kills = 0;
    let mut postgres_kills = 0;
    for cycle in 0..cycles {
        tokio::time::sleep(Duration::from_millis(100 + rng.below(700))).await;
        if rng.chance(70) {
            let i = rng.below(servers.len() as u64) as usize;
            eprintln!("cycle {cycle}: SIGKILL server {i}");
            servers[i].kill();
            server_kills += 1;
            // Sometimes leave it down for a while, so writers fail over to the other.
            tokio::time::sleep(Duration::from_millis(rng.below(500))).await;
            servers[i].start(&http).await;
        } else {
            eprintln!("cycle {cycle}: kill Postgres");
            shell(&pg_kill);
            postgres_kills += 1;
            tokio::time::sleep(Duration::from_millis(rng.below(500))).await;
            shell(&pg_start);
            // Servers stay up; their connections reconnect.
            for server in &mut servers {
                server.start(&http).await;
            }
        }
    }
    // Let writers settle their last changes on healthy servers.
    tokio::time::sleep(Duration::from_millis(500)).await;
    stop.store(true, Ordering::Relaxed);
    for task in tasks {
        tokio::time::timeout(RECOVERY, task)
            .await
            .expect("a writer could not settle its last change")
            .unwrap();
    }
    for server in &mut servers {
        server.kill();
    }

    let log = std::mem::take(&mut *log.lock().unwrap());
    let mut connection = database.connect().await;
    let report = check_invariants(&mut connection, &data_dir, &log).await;
    connection.close().await.ok();
    database.drop_database().await;
    eprintln!(
        "crash harness passed: seed {seed}, {server_kills} server kills, {postgres_kills} \
         Postgres kills, {report}, {} unknown outcomes retried",
        log.unknown_outcomes
    );
}

/// Panics with a description of the first broken invariant. Returns a summary.
async fn check_invariants(db: &mut PgConnection, data_dir: &Path, log: &Log) -> String {
    let head: i64 = sqlx::query_scalar("SELECT rev FROM head")
        .fetch_one(&mut *db)
        .await
        .unwrap();
    let rows: Vec<(i64, i64, String, Value)> =
        sqlx::query_as("SELECT rev, base_rev, idempotency_key, ops FROM changes ORDER BY rev")
            .fetch_all(&mut *db)
            .await
            .unwrap();

    // Revisions are gapless, and head is the last one.
    for (i, (rev, ..)) in rows.iter().enumerate() {
        assert_eq!(*rev, i as i64 + 1, "revision {} is missing", i + 1);
    }
    assert_eq!(
        head,
        rows.len() as i64,
        "head does not match the change log"
    );

    // Each idempotency key produced at most one revision.
    let mut by_key: HashMap<&str, (i64, i64, &Value)> = HashMap::new();
    for (rev, base_rev, key, ops) in &rows {
        assert!(
            by_key.insert(key, (*rev, *base_rev, ops)).is_none(),
            "key {key} produced two revisions"
        );
    }

    // Every acknowledged revision exists with exactly the ops that were sent, and nothing
    // that was refused was applied anyway.
    let mut committed = 0;
    let mut retried = 0;
    let mut conflicts = 0;
    let mut rejected = 0;
    let mut acked_revs = BTreeSet::new();
    for sent in &log.sent {
        if sent.attempts > 1 {
            retried += 1;
        }
        match &sent.answer {
            Answer::Committed(rev) => {
                committed += 1;
                let Some((stored_rev, base_rev, ops)) = by_key.get(sent.key.as_str()) else {
                    panic!(
                        "LOST: revision {rev} was acknowledged (key {}) but is not in the log",
                        sent.key
                    );
                };
                assert_eq!(
                    *stored_rev, *rev as i64,
                    "key {} was acknowledged as revision {rev} but stored as {stored_rev}",
                    sent.key
                );
                assert_eq!(
                    *base_rev, sent.base_rev as i64,
                    "base_rev of revision {rev}"
                );
                assert_eq!(
                    ops_set(ops),
                    ops_set(&Value::from(sent.ops.clone())),
                    "revision {rev} does not hold the ops that were sent"
                );
                assert!(acked_revs.insert(*rev), "revision {rev} acknowledged twice");
            }
            Answer::Conflict(paths) => {
                conflicts += 1;
                assert!(
                    !by_key.contains_key(sent.key.as_str()),
                    "key {} got a conflict on {paths:?} but was committed",
                    sent.key
                );
            }
            Answer::Rejected(code) => {
                rejected += 1;
                // The only refusals a writer can earn: anything else (such as
                // blob_not_uploaded after an acknowledged upload) is a bug.
                assert!(
                    code == "delete_of_missing_file" || code == "path_collision",
                    "key {} was refused with {code}",
                    sent.key
                );
                assert!(
                    !by_key.contains_key(sent.key.as_str()),
                    "key {} was rejected ({code}) but was committed",
                    sent.key
                );
            }
        }
    }
    // Every revision came from a writer and was acknowledged to it.
    assert_eq!(
        acked_revs.len(),
        rows.len(),
        "some revisions were never acknowledged"
    );

    // Replay the change log from revision 0, checking the merge rule as we go, and
    // compare every revision's tree with the stored one.
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    let mut last_changed: BTreeMap<String, i64> = BTreeMap::new();
    let mut change_files: BTreeSet<(String, i64)> = BTreeSet::new();
    for (rev, base_rev, _, ops) in &rows {
        let ops = ops.as_array().unwrap();
        for op in ops {
            let path = op["path"].as_str().unwrap();
            let changed = last_changed.get(path).copied().unwrap_or(0);
            assert!(
                changed <= *base_rev,
                "revision {rev} touched {path}, which changed in revision {changed}, after its \
                 base revision {base_rev}"
            );
        }
        for op in ops.iter().filter(|op| op["op"] == "delete") {
            let path = op["path"].as_str().unwrap();
            assert!(
                files.remove(path).is_some(),
                "revision {rev} deleted {path}, which did not exist"
            );
        }
        for op in ops.iter().filter(|op| op["op"] == "put") {
            let path = op["path"].as_str().unwrap();
            files.insert(path.to_owned(), op["hash"].as_str().unwrap().to_owned());
        }
        for op in ops {
            let path = op["path"].as_str().unwrap().to_owned();
            last_changed.insert(path.clone(), *rev);
            change_files.insert((path, *rev));
        }
        // A path is never both a file and a directory.
        for path in files.keys() {
            for ancestor in shunya_api::ancestors(path) {
                assert!(
                    !files.contains_key(ancestor),
                    "at revision {rev}, {ancestor} is a file with {path} below it"
                );
            }
        }
        let stored: BTreeMap<String, String> = sqlx::query_as(
            "SELECT path, hash FROM tree_entries
             WHERE kind = 'file' AND valid_from <= $1 AND $1 < valid_to",
        )
        .bind(rev)
        .fetch_all(&mut *db)
        .await
        .unwrap()
        .into_iter()
        .collect();
        assert_eq!(
            stored, files,
            "the stored tree at revision {rev} differs from a replay of the log"
        );
        let stored_dirs: BTreeSet<String> = sqlx::query_scalar(
            "SELECT path FROM tree_entries
             WHERE kind = 'dir' AND valid_from <= $1 AND $1 < valid_to",
        )
        .bind(rev)
        .fetch_all(&mut *db)
        .await
        .unwrap()
        .into_iter()
        .collect();
        let dirs: BTreeSet<String> = files
            .keys()
            .flat_map(|p| shunya_api::ancestors(p).map(str::to_owned))
            .collect();
        assert_eq!(stored_dirs, dirs, "directories at revision {rev}");
    }
    let current: BTreeMap<String, String> =
        sqlx::query_as("SELECT path, hash FROM tree_entries WHERE kind = 'file' AND valid_to = $1")
            .bind(CURRENT)
            .fetch_all(&mut *db)
            .await
            .unwrap()
            .into_iter()
            .collect();
    assert_eq!(
        current, files,
        "the current tree differs from a replay of the log"
    );
    let stored_last: BTreeMap<String, i64> =
        sqlx::query_as("SELECT path, changed_rev FROM path_changes")
            .fetch_all(&mut *db)
            .await
            .unwrap()
            .into_iter()
            .collect();
    assert_eq!(
        stored_last, last_changed,
        "path_changes differs from the log"
    );
    let stored_change_files: BTreeSet<(String, i64)> =
        sqlx::query_as("SELECT path, rev FROM change_files")
            .fetch_all(&mut *db)
            .await
            .unwrap()
            .into_iter()
            .collect();
    assert_eq!(
        stored_change_files, change_files,
        "change_files differs from the log"
    );

    // Every referenced blob exists and matches its hash.
    let hashes: Vec<String> =
        sqlx::query_scalar("SELECT DISTINCT hash FROM tree_entries WHERE kind = 'file'")
            .fetch_all(&mut *db)
            .await
            .unwrap();
    for h in &hashes {
        let path = data_dir.join("blobs").join(&h[0..2]).join(&h[2..4]).join(h);
        let bytes = std::fs::read(&path)
            .unwrap_or_else(|error| panic!("blob {h} is referenced but unreadable: {error}"));
        assert_eq!(&hash(&bytes), h, "blob {h} does not match its hash");
    }

    format!(
        "{} revisions ({committed} acknowledged, {conflicts} conflicts, {rejected} rejected, \
         {retried} settled only after a retry), {} blobs checked",
        rows.len(),
        hashes.len()
    )
}

/// Ops as a set of canonical strings, so their order does not matter.
fn ops_set(ops: &Value) -> BTreeSet<String> {
    ops.as_array()
        .unwrap()
        .iter()
        .map(|op| {
            format!(
                "{} {} {}",
                op["op"].as_str().unwrap(),
                op["path"].as_str().unwrap(),
                op["hash"].as_str().unwrap_or("")
            )
        })
        .collect()
}
