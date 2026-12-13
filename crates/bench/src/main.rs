//! `shunya-bench`: seeds a repository and drives the HTTP API to measure the v1 targets.
//!
//! Each subcommand starts its own server in this process, on a fresh database that it
//! drops at the end, unless `--url` points at a running server or `--database` names a
//! database to keep and reuse. See `docs/benchmarks.md`.

mod load;
mod seed;
mod stats;

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use sqlx::postgres::PgConnectOptions;
use sqlx::{AssertSqlSafe, ConnectOptions, Connection, Executor};

use crate::load::{Mix, Phase};

const DEFAULT_ADMIN_URL: &str = "postgres://shunya:shunya@127.0.0.1:54329/shunya";

#[derive(Parser)]
#[command(name = "shunya-bench", about = "Load tests for the Shunya server")]
struct Cli {
    #[command(flatten)]
    target: Target,
    #[command(subcommand)]
    command: Command,
}

#[derive(Args)]
struct Target {
    /// Drive a running server instead of starting one. Seeding still happens through it.
    #[arg(long, global = true)]
    url: Option<String>,

    /// Postgres in which to create the bench database.
    #[arg(
        long,
        global = true,
        env = "SHUNYA_BENCH_DATABASE_URL",
        default_value = DEFAULT_ADMIN_URL,
        hide_env_values = true
    )]
    database_url: String,

    /// Keep the database under this name, and reuse it (with its seeding) next time.
    /// File contents go to `bench-data/<name>`.
    #[arg(long, global = true)]
    database: Option<String>,

    /// Database connections for the server started here.
    #[arg(long, global = true, default_value_t = 10)]
    max_db_connections: u32,
}

#[derive(Args, Clone)]
struct LatencyArgs {
    /// Files in the repository before the run.
    #[arg(long, default_value_t = 1_000_000)]
    files: u64,
    /// Sustained arrival rate, merges per second.
    #[arg(long, default_value_t = 100.0)]
    rate: f64,
    /// Length of the sustained phase, in seconds.
    #[arg(long, default_value_t = 600)]
    duration: u64,
    /// Arrival rate of the burst that follows, merges per second (0 for none).
    #[arg(long, default_value_t = 200.0)]
    burst_rate: f64,
    /// Length of the burst, in seconds.
    #[arg(long, default_value_t = 60)]
    burst_duration: u64,
    #[command(flatten)]
    mix: Mix,
}

#[derive(Subcommand)]
enum Command {
    /// Throughput and latency of `POST /v1/changes` on a large repository, open loop.
    Merge {
        #[command(flatten)]
        latency: LatencyArgs,
    },
    /// The same latency run with a long history already in the log.
    History {
        #[command(flatten)]
        latency: LatencyArgs,
        /// Revisions in the log before the run.
        #[arg(long, default_value_t = 1_000_000)]
        revisions: u64,
    },
    /// Listing and downloading a fixed set of 100 files as the repository grows.
    Checkout {
        /// Repository sizes to measure at, in files, ascending.
        #[arg(long, value_delimiter = ',', default_value = "10000,100000,1000000")]
        sizes: Vec<u64>,
        /// Checkouts timed at each size.
        #[arg(long, default_value_t = 50)]
        repeats: usize,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(run(cli))
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let target = Running::start(&cli.target).await?;
    println!("server: {}", target.url);
    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(1024)
        .timeout(Duration::from_secs(60))
        .build()?;
    let api = seed::Api::new(http, &target.url);
    let result = match cli.command {
        Command::Merge { latency } => latency_run(&api, &latency, 0).await,
        Command::History { latency, revisions } => latency_run(&api, &latency, revisions).await,
        Command::Checkout { sizes, repeats } => checkout(&api, &sizes, repeats).await,
    };
    target.finish().await;
    result
}

async fn latency_run(api: &seed::Api, args: &LatencyArgs, revisions: u64) -> anyhow::Result<()> {
    seed::files(api, args.files).await?;
    if revisions > 0 {
        seed::revisions(api, args.files, revisions).await?;
    }
    let head = api.head().await?;
    println!(
        "repository: {} files, {} revisions in the log",
        args.files, head
    );
    let mut phases = vec![Phase {
        name: "sustained",
        rate: args.rate,
        duration: Duration::from_secs(args.duration),
    }];
    if args.burst_rate > 0.0 && args.burst_duration > 0 {
        phases.push(Phase {
            name: "burst",
            rate: args.burst_rate,
            duration: Duration::from_secs(args.burst_duration),
        });
    }
    load::run(api, args.files, &args.mix, &phases).await
}

async fn checkout(api: &seed::Api, sizes: &[u64], repeats: usize) -> anyhow::Result<()> {
    let mut medians = Vec::new();
    println!(
        "checkout of {} (100 files), {repeats} times per size",
        seed::CHECKOUT_DIR
    );
    println!("| Files | Median | p90 | Listing median |");
    println!("|---|---|---|---|");
    for &size in sizes {
        seed::files(api, size).await?;
        let mut totals = Vec::new();
        let mut listings = Vec::new();
        // One untimed pass, so every size starts from the same warm caches.
        seed::checkout(api).await?;
        for _ in 0..repeats {
            let (listing, total) = seed::checkout(api).await?;
            listings.push(listing);
            totals.push(total);
        }
        let median = stats::percentile(&mut totals, 50.0);
        println!(
            "| {size} | {} | {} | {} |",
            stats::ms(median),
            stats::ms(stats::percentile(&mut totals, 90.0)),
            stats::ms(stats::percentile(&mut listings, 50.0)),
        );
        medians.push((size, median));
    }
    if let (Some((small, first)), Some((large, last))) = (medians.first(), medians.last())
        && small != large
    {
        let ratio = last.as_secs_f64() / first.as_secs_f64();
        let verdict = if ratio <= 1.5 { "meets" } else { "misses" };
        println!(
            "median at {large} files is {ratio:.2}x the median at {small} files: {verdict} the \
             1.5x target"
        );
    }
    Ok(())
}

/// The server under test: started here, or an outside one.
struct Running {
    url: String,
    /// Dropping the sender stops the server started here.
    stop: Option<std::sync::mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    drop_database: Option<(PgConnectOptions, String)>,
    _data_dir: Option<tempfile::TempDir>,
}

impl Running {
    async fn start(target: &Target) -> anyhow::Result<Self> {
        if let Some(url) = &target.url {
            return Ok(Self {
                url: url.trim_end_matches('/').to_owned(),
                stop: None,
                thread: None,
                drop_database: None,
                _data_dir: None,
            });
        }
        let admin =
            PgConnectOptions::from_str(&target.database_url).context("invalid database URL")?;
        let (name, keep) = match &target.database {
            Some(name) => (name.clone(), true),
            None => (
                format!("shunya_bench_{}", uuid::Uuid::new_v4().simple()),
                false,
            ),
        };
        if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            anyhow::bail!("--database may hold only letters, digits and _");
        }
        let mut connection = admin
            .connect()
            .await
            .context("cannot connect to Postgres (docker compose up -d --wait)")?;
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
                .bind(&name)
                .fetch_one(&mut connection)
                .await?;
        if !exists {
            connection
                .execute(AssertSqlSafe(format!("CREATE DATABASE {name}")))
                .await?;
        }
        connection.close().await?;
        let database_url = admin.clone().database(&name).to_url_lossy().to_string();
        let (data_dir, temp) = if keep {
            (PathBuf::from("bench-data").join(&name), None)
        } else {
            let temp = tempfile::tempdir()?;
            (temp.path().to_owned(), Some(temp))
        };
        if keep {
            println!("database {name} (kept), contents in {}", data_dir.display());
        }

        // The server gets its own runtime and threads, as it would in its own process.
        let (url_sender, url_receiver) = tokio::sync::oneshot::channel();
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let config = shunya_server::Config {
            database_url,
            data_dir,
            listen: ([127, 0, 0, 1], 0).into(),
            max_db_connections: target.max_db_connections,
            commit_queue_capacity: 4096,
        };
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Runtime::new().expect("server runtime");
            runtime.block_on(async move {
                let server = match shunya_server::Server::bind(config).await {
                    Ok(server) => server,
                    Err(error) => {
                        let _ = url_sender.send(Err(error));
                        return;
                    }
                };
                let url = format!("http://{}", server.local_addr().expect("address"));
                let task = tokio::spawn(server.serve());
                let _ = url_sender.send(Ok(url));
                // Wait for the stop signal without blocking the runtime.
                let _ = tokio::task::spawn_blocking(move || stopped.recv()).await;
                task.abort();
            });
        });
        let url = url_receiver
            .await
            .context("the server thread stopped")?
            .context("cannot start the server")?;
        Ok(Self {
            url,
            stop: Some(stop),
            thread: Some(thread),
            drop_database: (!keep).then_some((admin, name)),
            _data_dir: temp,
        })
    }

    async fn finish(mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if let Some((admin, name)) = self.drop_database.take()
            && let Ok(mut connection) = admin.connect().await
        {
            let sql = format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)");
            let _ = connection.execute(AssertSqlSafe(sql)).await;
        }
    }
}
