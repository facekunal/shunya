//! The open-loop merge generator: changes arrive at a fixed rate whatever the server
//! does, so a slow server cannot hide its latency by slowing the client down.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clap::Args;
use serde_json::{Value, json};

use crate::seed::Api;
use crate::stats::{ms, percentile};

/// Which changes are sent.
#[derive(Args, Clone, Debug)]
pub struct Mix {
    /// Percent of merges that edit one of 10 hot files, based on the newest revision the
    /// generator knows of. Two of these in flight at once on one file conflict.
    #[arg(long, default_value_t = 10)]
    pub hot_percent: u64,
    /// Percent of merges that edit a hot file based on a revision 1,000 behind: these
    /// nearly always conflict, as an agent with a stale checkout would.
    #[arg(long, default_value_t = 2)]
    pub stale_percent: u64,
}

pub struct Phase {
    pub name: &'static str,
    pub rate: f64,
    pub duration: Duration,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Committed,
    Conflict,
    Error,
}

#[derive(Clone, Copy)]
struct Sample {
    /// When the change was due to be sent, from the start of the phase.
    due: Duration,
    /// From sending the request to receiving the reply.
    latency: Duration,
    /// How late the generator sent it.
    lag: Duration,
    outcome: Outcome,
}

/// SplitMix64.
fn mix64(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn change(api: &Api, files: u64, mix: &Mix, n: u64, head: u64) -> (u64, Vec<Value>) {
    let mut r = mix64(n);
    let mut next = || {
        r = mix64(r);
        r
    };
    let roll = next() % 100;
    let hot = |k: u64| files - 1 - (k % 10.min(files));
    if roll < mix.stale_percent {
        (head.saturating_sub(1000), vec![api.put(hot(next()))])
    } else if roll < mix.stale_percent + mix.hot_percent {
        (head, vec![api.put(hot(next()))])
    } else {
        let count = 1 + next() % 3;
        let chosen: BTreeSet<u64> = (0..count).map(|_| next() % files).collect();
        (head, chosen.into_iter().map(|i| api.put(i)).collect())
    }
}

pub async fn run(api: &Api, files: u64, mix: &Mix, phases: &[Phase]) -> anyhow::Result<()> {
    let head = Arc::new(AtomicU64::new(api.head().await?));
    let mut verdicts = Vec::new();
    let mut n = 0u64;
    for phase in phases {
        println!(
            "\n{}: {} merges/s for {} s (open loop), mix {mix:?}",
            phase.name,
            phase.rate,
            phase.duration.as_secs()
        );
        let samples = Arc::new(Mutex::new(Vec::new()));
        let interval = Duration::from_secs_f64(1.0 / phase.rate);
        let total = (phase.rate * phase.duration.as_secs_f64()).round() as u64;
        let start = Instant::now();
        let mut tasks = Vec::with_capacity(total as usize);
        for k in 0..total {
            let due = interval * k as u32;
            tokio::time::sleep_until((start + due).into()).await;
            n += 1;
            let (base_rev, ops) = change(api, files, mix, n, head.load(Ordering::Relaxed));
            let api = api.clone();
            let head = head.clone();
            let samples = samples.clone();
            tasks.push(tokio::spawn(async move {
                let body = json!({
                    "base_rev": base_rev,
                    "idempotency_key": uuid::Uuid::new_v4().to_string(),
                    "author": "bench", "message": "bench", "ops": ops,
                });
                let sent = Instant::now();
                let lag = sent.duration_since(start + due);
                let reply = api
                    .http
                    .post(format!("{}/v1/changes", api.url))
                    .json(&body)
                    .send()
                    .await;
                let outcome = match reply {
                    Ok(response) if response.status() == 200 => {
                        if let Ok(body) = response.json::<Value>().await
                            && let Some(rev) = body["rev"].as_u64()
                        {
                            head.fetch_max(rev, Ordering::Relaxed);
                        }
                        Outcome::Committed
                    }
                    Ok(response) if response.status() == 409 => {
                        let _ = response.bytes().await;
                        Outcome::Conflict
                    }
                    _ => Outcome::Error,
                };
                let latency = sent.elapsed();
                samples.lock().unwrap().push(Sample {
                    due,
                    latency,
                    lag,
                    outcome,
                });
            }));
        }
        let sending = start.elapsed();
        for task in tasks {
            task.await?;
        }
        let samples = std::mem::take(&mut *samples.lock().unwrap());
        verdicts.push(report(phase, &samples, sending));
    }
    println!();
    for verdict in &verdicts {
        println!("{verdict}");
    }
    Ok(())
}

fn report(phase: &Phase, samples: &[Sample], sending: Duration) -> String {
    let count = |o: Outcome| samples.iter().filter(|s| s.outcome == o).count();
    let (committed, conflicts, errors) = (
        count(Outcome::Committed),
        count(Outcome::Conflict),
        count(Outcome::Error),
    );
    let mut all: Vec<Duration> = samples.iter().map(|s| s.latency).collect();
    let mut ok: Vec<Duration> = samples
        .iter()
        .filter(|s| s.outcome == Outcome::Committed)
        .map(|s| s.latency)
        .collect();
    let mut lags: Vec<Duration> = samples.iter().map(|s| s.lag).collect();
    let rate = samples.len() as f64 / sending.as_secs_f64();
    println!(
        "sent {} in {:.1} s ({rate:.1}/s): {committed} committed ({:.1}/s), {conflicts} \
         conflicts ({:.2}%), {errors} errors",
        samples.len(),
        sending.as_secs_f64(),
        committed as f64 / sending.as_secs_f64(),
        100.0 * conflicts as f64 / samples.len().max(1) as f64,
    );
    println!("| Latency | p50 | p90 | p99 | p99.9 | max |");
    println!("|---|---|---|---|---|---|");
    for (name, values) in [("all replies", &mut all), ("committed", &mut ok)] {
        println!(
            "| {name} | {} | {} | {} | {} | {} |",
            ms(percentile(values, 50.0)),
            ms(percentile(values, 90.0)),
            ms(percentile(values, 99.0)),
            ms(percentile(values, 99.9)),
            ms(percentile(values, 100.0)),
        );
    }
    println!(
        "generator lag: p99 {}, max {}",
        ms(percentile(&mut lags, 99.0)),
        ms(percentile(&mut lags, 100.0))
    );
    // p99 per minute, to show whether latency drifts during the run.
    let minutes = phase.duration.as_secs().div_ceil(60);
    if minutes > 1 {
        let mut line = String::from("p99 by minute:");
        for minute in 0..minutes {
            let mut values: Vec<Duration> = samples
                .iter()
                .filter(|s| s.due.as_secs() / 60 == minute)
                .map(|s| s.latency)
                .collect();
            line.push_str(&format!(" {}", ms(percentile(&mut values, 99.0))));
        }
        println!("{line}");
    }
    let p99 = percentile(&mut all, 99.0);
    let met = p99 < Duration::from_millis(500) && errors == 0;
    format!(
        "{}: {:.0}/s target, {rate:.1}/s sent, p99 {} over all replies, {errors} errors: {}",
        phase.name,
        phase.rate,
        ms(p99),
        if met {
            "meets the target"
        } else {
            "MISSES the target"
        }
    )
}
