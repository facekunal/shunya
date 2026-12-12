//! A real server for tests, each with its own database and data directory.
//!
//! Needs a Postgres whose user may create databases. Set `SHUNYA_TEST_DATABASE_URL`
//! to use one other than the `docker-compose.yml` default.

use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use sqlx::postgres::{PgConnectOptions, PgConnection};
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, Executor};
use tempfile::TempDir;
use tokio::task::JoinHandle;

use crate::{Config, Server};

const DEFAULT_ADMIN_URL: &str = "postgres://shunya:shunya@127.0.0.1:54329/shunya";

// Tests run in parallel, and stock Postgres allows only 100 connections in total.
const POOL_SIZE: u32 = 3;

/// A running server. Dropping it stops the server. The database and data directory
/// are deleted when the last server using them is dropped.
pub struct TestServer {
    /// Base URL, such as `http://127.0.0.1:50123`.
    pub url: String,
    task: JoinHandle<std::io::Result<()>>,
    pub database: Arc<TestDatabase>,
    pub data_dir: Arc<TempDir>,
}

impl TestServer {
    /// Panics on failure, which is what a test wants.
    pub async fn start() -> Self {
        let database = Arc::new(TestDatabase::create().await);
        let data_dir = Arc::new(tempfile::tempdir().expect("create a temporary data directory"));
        Self::start_on(database, data_dir).await
    }

    /// Like [`TestServer::start`], with changes to the configuration.
    pub async fn start_with(configure: impl FnOnce(&mut Config)) -> Self {
        let database = Arc::new(TestDatabase::create().await);
        let data_dir = Arc::new(tempfile::tempdir().expect("create a temporary data directory"));
        let mut config = test_config(&database.url, data_dir.path());
        configure(&mut config);
        Self::bind(config, database, data_dir).await
    }

    /// Another server process on the same database and data directory, as in a
    /// deployment with several processes, or after a restart.
    pub async fn start_sibling(&self) -> Self {
        Self::start_on(self.database.clone(), self.data_dir.clone()).await
    }

    async fn start_on(database: Arc<TestDatabase>, data_dir: Arc<TempDir>) -> Self {
        let config = test_config(&database.url, data_dir.path());
        Self::bind(config, database, data_dir).await
    }

    async fn bind(config: Config, database: Arc<TestDatabase>, data_dir: Arc<TempDir>) -> Self {
        let server = Server::bind(config).await.expect("start the test server");
        let url = format!("http://{}", server.local_addr().expect("local address"));
        Self {
            url,
            task: tokio::spawn(server.serve()),
            database,
            data_dir,
        }
    }
}

fn test_config(database_url: &str, data_dir: &Path) -> Config {
    Config {
        database_url: database_url.to_owned(),
        data_dir: data_dir.to_owned(),
        listen: ([127, 0, 0, 1], 0).into(),
        max_db_connections: POOL_SIZE,
        commit_queue_capacity: 1024,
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
