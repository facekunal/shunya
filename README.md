# Shunya

A centralised, server-side version control system built for thousands of AI agents committing to one large monorepo.

## Problem statement

Git assumes every client holds a copy of the repository and coordinates changes by pushing to a shared branch. With thousands of AI agents committing to one large monorepo, clones and fetches become too heavy, and pushes keep colliding on the same branch.

**Build a centralised, server-side version control system** where clients fetch only what they need, and non-conflicting changes merge without manual rebasing.

## Targets

- 1 million merges a day (about 12/s average, 100+/s peak)
- p99 merge latency under 500 ms
- Checkout cost that depends on the files you use, not on repo size
- No lost or silently overwritten changes, even after crashes

## Out of scope (v1)

Offline work, branches, line-level merging, permissions and Git compatibility.

## Core challenge

Keeping one consistent, ordered history while handling high write concurrency.

## Running and testing locally

You need [rustup](https://rustup.rs) and Docker with Compose. `rust-toolchain.toml` picks the Rust version.

Start Postgres 16. It listens on `127.0.0.1:54329`, so it does not clash with a Postgres on the usual port.

```sh
docker compose up -d --wait
```

Run the server:

```sh
export SHUNYA_DATABASE_URL=postgres://shunya:shunya@127.0.0.1:54329/shunya
export SHUNYA_DATA_DIR=./data
cargo run -p shunya-server
curl -i http://127.0.0.1:7420/healthz   # in another terminal
```

| Variable | Meaning | Default |
|---|---|---|
| `SHUNYA_DATABASE_URL` | Postgres connection URL | required |
| `SHUNYA_DATA_DIR` | Directory for file contents | required |
| `SHUNYA_LISTEN` | Address to listen on | `127.0.0.1:7420` |

There is no authentication, so only listen on a trusted network. Migrations run when the server starts.

## HTTP API

Hashes are SHA-256, written as 64 lowercase hex digits. Errors are JSON: `{"error": "<code>", "message": "..."}`.

### File contents

| Request | Reply |
|---|---|
| `PUT /v1/blobs/{hash}` with the raw bytes | 201 if stored, 200 if already present, 400 `hash_mismatch` if the bytes do not hash to `{hash}`, 413 `too_large` above 16 MiB |
| `GET /v1/blobs/{hash}` | The bytes, or 404 |
| `POST /v1/blobs/missing` with `{"hashes": [...]}` | `{"missing": [...]}`: the hashes the server lacks, in request order, without repeats. At most 10,000 hashes. |

Contents are stored under `$SHUNYA_DATA_DIR/blobs/ab/cd/<hash>`. A 200 or 201 is sent only once the bytes and the directory entries that name them are synced to disk. Every server process must use the same `SHUNYA_DATA_DIR`.

The CLI is `cargo run -p shunya-cli -- --help`. It has no commands yet.

Run the checks, which CI also runs:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Each test server creates its own database and drops it afterwards, so the database user needs permission to create databases. To test against another Postgres, set `SHUNYA_TEST_DATABASE_URL`. A test run that is killed can leave `shunya_test_*` databases behind; `docker compose down -v` deletes them, along with all other local data.
