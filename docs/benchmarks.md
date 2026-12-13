# Benchmarks

How the v1 performance targets were measured, and the results. The load tool is `crates/bench` (package `shunya-bench`). It seeds a repository through the HTTP API and drives it with an open-loop generator: changes arrive at a fixed rate whatever the server does, so a slow server cannot hide its latency by slowing the client down.

## Reproducing

Start Postgres as for development (`docker compose up -d --wait`). Each command starts its own server in the same process, on its own runtime and threads, with a fresh database that it drops at the end.

| Measurement | Command |
|---|---|
| Throughput and latency on 1M files | `cargo run --release -p shunya-bench -- merge` |
| The same with 1M revisions in the log | `cargo run --release -p shunya-bench -- history` |
| Checkout cost at 10k, 100k and 1M files | `cargo run --release -p shunya-bench -- checkout` |

Options, all with the defaults the targets call for (`--help` lists them):

- `merge` and `history`: `--files 1000000`, `--rate 100 --duration 600` (sustained), `--burst-rate 200 --burst-duration 60`, `--hot-percent 10 --stale-percent 2`. `history` adds `--revisions 1000000`.
- `checkout`: `--sizes 10000,100000,1000000 --repeats 50`.
- Any command: `--database NAME` keeps the database (and its file contents in `bench-data/NAME`) and reuses it next time, so seeding is not repeated. `--url` drives a running server instead. `SHUNYA_BENCH_DATABASE_URL` names another Postgres.

### What the generator sends

- The repository: file `i` is `p{i/10000}/q{(i/100)%100}/f{i%100}.txt`, so 100 files per directory. Files share 1,000 distinct contents, so a million files are not a million blobs. Seeding uses changes of 10,000 files; `history` then adds one-file changes, 256 in flight, until the log holds the requested number of revisions.
- Each merge is `POST /v1/changes` with blobs already uploaded. Latency is from sending the request to receiving the reply. Requests are due at fixed intervals; the generator's lag behind that schedule is reported too, and stayed in single-digit milliseconds.
- The mix: 88% put 1 to 3 random files of the million, based on the newest revision the generator knows of. 10% put one of 10 hot files the same way, so two in flight on one file conflict. 2% put a hot file based on a revision 1,000 behind, as an agent with a stale checkout would; these nearly always conflict. Conflicting changes count in the latency figures.
- Checkout: list `p000/q00` recursively (`GET /v1/tree`), then download its 100 files one after another, as `shunya add` does. One untimed pass warms caches at each size, then 50 timed passes. The repository grows in place from 10k to 100k to 1M files, so the same 100 files are fetched each time.

## Setup for the recorded results

- Hardware: a cloud VM with 4 vCPUs (Intel Xeon @ 2.30GHz), 15 GiB RAM, one virtual disk (ext4, mounted `nobarrier`, so fsync does not wait for a device cache flush and is cheaper than on most real disks).
- Postgres 16.16 from `docker-compose.yml`, untuned: `shared_buffers` 128 MB, `fsync` and `synchronous_commit` on.
- Server: release build, in the bench process, 10 database connections, commit queue 4,096. Rust 1.97.1.
- The generator, the server and Postgres share the 4 vCPUs.
- Date: 2026-12-12, commit of this pull request.

## Results

All targets are met on this machine.

| Target | Result |
|---|---|
| 100 merges/s for 10 minutes on 1M files, p99 under 500 ms | p99 **16.0 ms** |
| 200 merges/s burst for 1 minute on 1M files, p99 under 500 ms | p99 **249.7 ms** |
| The same with 1M revisions in the log | p99 **12.2 ms** sustained, **125.4 ms** burst |
| Checkout at 1M files at most 1.5x the time at 10k | **0.94x** (14.4 ms against 15.3 ms) |

### Throughput and latency on 1M files (`merge`)

1,000,000 files, 100 revisions in the log at the start. Seeding took 27 s.

| Phase | Sent | Committed | Conflicts | Errors |
|---|---|---|---|---|
| 100/s for 600 s | 60,000 at 100.0/s | 58,791 (98.0/s) | 1,209 (2.02%) | 0 |
| 200/s for 60 s | 12,000 at 200.0/s | 11,734 (195.6/s) | 266 (2.22%) | 0 |

| Latency, all replies | p50 | p90 | p99 | p99.9 | max |
|---|---|---|---|---|---|
| 100/s | 4.2 ms | 5.7 ms | 16.0 ms | 337.9 ms | 616.8 ms |
| 200/s | 3.8 ms | 6.1 ms | 249.7 ms | 573.0 ms | 627.9 ms |

p99 by minute at 100/s: 9.1, 20.7, 16.9, 7.7, 157.0, 9.1, 92.2, 10.0, 9.5 and 66.7 ms. Generator lag: p99 2.1 ms, max 17.8 ms.

### With 1M revisions in the log (`history`)

The same repository with one-file changes added until the log held 1,000,000 revisions (about 485/s, 256 in flight, about 32 minutes), then the same two phases.

| Phase | Sent | Committed | Conflicts | Errors |
|---|---|---|---|---|
| 100/s for 600 s | 60,000 at 100.0/s | 58,798 (98.0/s) | 1,202 (2.00%) | 0 |
| 200/s for 60 s | 12,000 at 200.0/s | 11,743 (195.7/s) | 257 (2.14%) | 0 |

| Latency, all replies | p50 | p90 | p99 | p99.9 | max |
|---|---|---|---|---|---|
| 100/s | 3.5 ms | 4.4 ms | 12.2 ms | 224.0 ms | 420.4 ms |
| 200/s | 3.4 ms | 4.6 ms | 125.4 ms | 543.2 ms | 598.7 ms |

p99 by minute at 100/s: 6.4, 6.6, 33.7, 19.4, 6.5, 75.9, 35.7, 5.5, 7.4 and 7.2 ms. A long history does not slow merges down: a merge reads only the current state of the paths it touches.

### Checkout cost (`checkout`)

Listing `p000/q00` and downloading its 100 files, 50 timed checkouts per size.

| Files in the repository | Median | p90 | Listing median |
|---|---|---|---|
| 10,000 | 15.3 ms | 16.6 ms | 1.4 ms |
| 100,000 | 15.4 ms | 16.2 ms | 1.3 ms |
| 1,000,000 | 14.4 ms | 15.5 ms | 1.4 ms |

The median at 1M files is 0.94x the median at 10k. Almost all of the time is the 100 sequential downloads; the listing is an index range scan whose cost does not depend on the repository's size.

## Notes

- **Headroom.** Every commit, from every server process, takes the lock on the single `head` row, so one committer at a time decides and applies changes. Seeding `history` with 256 changes in flight reached about 485 merges/s, which is roughly this machine's ceiling with this design: about 2.4 times the burst rate. Most of a change's cost is a dozen round trips to Postgres inside the transaction, so evaluating a batch's changes together would raise it if a higher target comes.
- **Tail latency.** p99.9 and max are 220 to 630 ms in every run, and the 200/s burst p99 is the closest figure to the target (250 ms). Postgres logged a checkpoint started by WAL volume about every minute during the runs (`max_wal_size` is the default 1 GB), and the slow minutes look like those moments, but I did not prove the link. Raising `max_wal_size` and `checkpoint_timeout` would be the first thing to try; it does not weaken durability. Nothing here was tuned.
- **Fsync is cheap here.** The VM's disk is mounted `nobarrier`, so commits on a real disk that flushes its cache would pay more per transaction. Group commit (several changes per transaction) is what keeps this from scaling with the merge rate.
- **One machine.** The generator, server and Postgres compete for the same 4 vCPUs, which inflates every figure a little.
