use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;
use shunya_server::{Config, Server};
use tracing_subscriber::EnvFilter;

/// Shunya version control server.
#[derive(Parser)]
#[command(name = "shunya-server", version)]
struct Args {
    /// Postgres connection URL.
    // The URL carries a password, so --help must not print the current value.
    #[arg(long, env = "SHUNYA_DATABASE_URL", hide_env_values = true)]
    database_url: String,

    /// Directory for file contents.
    #[arg(long, env = "SHUNYA_DATA_DIR")]
    data_dir: PathBuf,

    /// Address to listen on. There is no authentication: keep it private.
    #[arg(long, env = "SHUNYA_LISTEN", default_value = "127.0.0.1:7420")]
    listen: SocketAddr,

    /// Size of the database connection pool.
    #[arg(long, default_value_t = 10)]
    max_db_connections: u32,

    /// How many changes may wait to be committed before new ones are refused with 503.
    #[arg(long, default_value_t = 4096)]
    commit_queue_capacity: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let server = Server::bind(Config {
        database_url: args.database_url,
        data_dir: args.data_dir,
        listen: args.listen,
        max_db_connections: args.max_db_connections,
        commit_queue_capacity: args.commit_queue_capacity,
    })
    .await?;
    tracing::info!("listening on {}", server.local_addr()?);
    server.serve().await?;
    Ok(())
}
