//! A real server for tests, each with its own database and data directory.
//!
//! Needs a Postgres whose user may create databases. Set `SHUNYA_TEST_DATABASE_URL`
//! to use one other than the `docker-compose.yml` default.

use std::str::FromStr;

use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, Executor};
use tempfile::TempDir;
use tokio::task::JoinHandle;

use crate::{Config, Server};

const DEFAULT_ADMIN_URL: &str = "postgres://shunya:shunya@127.0.0.1:54329/shunya";

// Tests run in parallel, and stock Postgres allows only 100 connections in total.
const POOL_SIZE: u32 = 3;

/// A running server. Dropping it stops the server and deletes its database and files.
pub struct TestServer {
    /// Base URL, such as `http://127.0.0.1:50123`.
    pub url: String,
    task: JoinHandle<std::io::Result<()>>,
    pub database: TestDatabase,
    pub data_dir: TempDir,
}

impl TestServer {
    /// Panics on failure, which is what a test wants.
    pub async fn start() -> Self {
        let database = TestDatabase::create().await;
        let data_dir = tempfile::tempdir().expect("create a temporary data directory");
        let server = Server::bind(Config {
            database_url: database.url.clone(),
            data_dir: data_dir.path().to_owned(),
            listen: ([127, 0, 0, 1], 0).into(),
            max_db_connections: POOL_SIZE,
        })
        .await
        .expect("start the test server");
        let url = format!("http://{}", server.local_addr().expect("local address"));
        Self {
            url,
            task: tokio::spawn(server.serve()),
            database,
            data_dir,
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A freshly created database, dropped with this value.
pub struct TestDatabase {
    pub url: String,
    name: String,
    admin: PgConnectOptions,
}

impl TestDatabase {
    async fn create() -> Self {
        let admin_url = std::env::var("SHUNYA_TEST_DATABASE_URL")
            .unwrap_or_else(|_| DEFAULT_ADMIN_URL.to_owned());
        let admin = PgConnectOptions::from_str(&admin_url).expect("parse the database URL");
        let name = format!("shunya_test_{}", uuid::Uuid::new_v4().simple());
        execute(&admin, format!("CREATE DATABASE {name}"))
            .await
            .expect("create a test database; is Postgres up? (docker compose up -d --wait)");
        let url = admin.clone().database(&name).to_url_lossy().to_string();
        Self { url, name, admin }
    }
}

impl Drop for TestDatabase {
    fn drop(&mut self) {
        let admin = self.admin.clone();
        // FORCE disconnects the server's pool, which may still be open.
        let sql = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.name);
        // `drop` cannot await, so run the query on its own thread and runtime.
        let dropped = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(sqlx::Error::Io)?;
            runtime.block_on(execute(&admin, sql))
        })
        .join();
        // Never panic here: it would abort a test that is already failing.
        if !matches!(dropped, Ok(Ok(()))) {
            eprintln!("warning: could not drop test database {}", self.name);
        }
    }
}

/// Runs one statement built from a name this module generated.
async fn execute(options: &PgConnectOptions, sql: String) -> Result<(), sqlx::Error> {
    let mut connection: PgConnection = options.connect().await?;
    connection.execute(AssertSqlSafe(sql)).await?;
    connection.close().await
}
