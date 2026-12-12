//! The Shunya server, as a library so that tests can run it in-process.

pub mod blobs;
mod changes;
mod committer;
mod error;
pub mod read;
#[cfg(feature = "testing")]
pub mod testing;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use axum::Router;
use axum::extract::{FromRef, State};
use axum::http::StatusCode;
use axum::routing::get;
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::net::TcpListener;

use crate::blobs::BlobStore;
use crate::changes::CommitQueue;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

/// Everything the server needs to start.
pub struct Config {
    pub database_url: String,
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    pub max_db_connections: u32,
    /// How many changes may wait for the committer before new ones get 503.
    pub commit_queue_capacity: usize,
}

/// A server that is connected, migrated and listening, but not yet answering.
pub struct Server {
    listener: TcpListener,
    router: Router,
}

impl Server {
    pub async fn bind(config: Config) -> anyhow::Result<Self> {
        std::fs::create_dir_all(&config.data_dir).with_context(|| {
            format!("cannot create data directory {}", config.data_dir.display())
        })?;
        let blobs = BlobStore::open(&config.data_dir).with_context(|| {
            format!(
                "cannot open the content store in {}",
                config.data_dir.display()
            )
        })?;
        let options = PgConnectOptions::from_str(&config.database_url)
            .context("invalid database URL")?
            // A commit is reported only once it is on disk, whatever the server default.
            .options([("synchronous_commit", "on")]);
        let pool = PgPoolOptions::new()
            .max_connections(config.max_db_connections)
            .acquire_timeout(CONNECT_TIMEOUT)
            .connect_with(options)
            .await
            .context("cannot connect to the database")?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .context("database migration failed")?;
        let listener = TcpListener::bind(config.listen)
            .await
            .with_context(|| format!("cannot listen on {}", config.listen))?;
        let (sender, receiver) = tokio::sync::mpsc::channel(config.commit_queue_capacity.max(1));
        // Stops when the router, which holds the only sender, is dropped.
        tokio::spawn(committer::run(pool.clone(), receiver));
        Ok(Self {
            listener,
            router: router(AppState {
                pool,
                blobs: Arc::new(blobs),
                commits: CommitQueue(sender),
            }),
        })
    }

    /// The bound address, which differs from the configured one when the port was 0.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub async fn serve(self) -> std::io::Result<()> {
        axum::serve(self.listener, self.router).await
    }
}

/// What request handlers share.
#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub blobs: Arc<BlobStore>,
    commits: CommitQueue,
}

impl FromRef<AppState> for CommitQueue {
    fn from_ref(state: &AppState) -> Self {
        state.commits.clone()
    }
}

impl FromRef<AppState> for PgPool {
    fn from_ref(state: &AppState) -> Self {
        state.pool.clone()
    }
}

impl FromRef<AppState> for Arc<BlobStore> {
    fn from_ref(state: &AppState) -> Self {
        state.blobs.clone()
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .merge(blobs::routes())
        .merge(changes::routes())
        .merge(read::routes())
        .with_state(state)
}

async fn healthz(State(pool): State<PgPool>) -> StatusCode {
    let ping = sqlx::query("SELECT 1").execute(&pool);
    match tokio::time::timeout(HEALTH_TIMEOUT, ping).await {
        Ok(Ok(_)) => StatusCode::OK,
        Ok(Err(error)) => {
            tracing::warn!(%error, "health check failed");
            StatusCode::SERVICE_UNAVAILABLE
        }
        Err(_) => {
            tracing::warn!("health check timed out");
            StatusCode::SERVICE_UNAVAILABLE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn healthz_is_503_when_the_database_is_unreachable() {
        // Nothing listens on port 1, and a lazy pool connects only when used.
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://u:p@127.0.0.1:1/none")
            .unwrap();

        let status = healthz(State(pool)).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
}
