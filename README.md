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

Run the checks, which CI also runs:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Each test server creates its own database and drops it afterwards, so the database user needs permission to create databases. To test against another Postgres, set `SHUNYA_TEST_DATABASE_URL`. A test run that is killed can leave `shunya_test_*` databases behind; `docker compose down -v` deletes them, along with all other local data.

## HTTP API

Hashes are SHA-256, written as 64 lowercase hex digits. Errors are JSON: `{"error": "<code>", "message": "..."}`.

### File contents

| Request | Reply |
|---|---|
| `PUT /v1/blobs/{hash}` with the raw bytes | 201 if stored, 200 if already present, 400 `hash_mismatch` if the bytes do not hash to `{hash}`, 413 `too_large` above 16 MiB |
| `GET /v1/blobs/{hash}` | The bytes, or 404 |
| `POST /v1/blobs/missing` with `{"hashes": [...]}` | `{"missing": [...]}`: the hashes the server lacks, in request order, without repeats. At most 10,000 hashes. |

Contents are stored under `$SHUNYA_DATA_DIR/blobs/ab/cd/<hash>`. A 200 or 201 is sent only once the bytes and the directory entries that name them are synced to disk. Every server process must use the same `SHUNYA_DATA_DIR`.

### Changes

`GET /v1/head` returns `{"rev": N}`. An empty repository is at revision 0.

`POST /v1/changes` submits a change made against `base_rev`:

```json
{"base_rev": 41, "idempotency_key": "<uuid>", "author": "agent-7", "message": "...",
 "ops": [{"op": "put", "path": "src/a.rs", "hash": "<sha256>"},
         {"op": "delete", "path": "src/b.rs"}]}
```

| Status | Meaning |
|---|---|
| 200 `{"rev": 57}` | Committed and durable. A retry with the same key and body returns the same revision. |
| 409 `conflict` | Nothing applied. `conflicts` lists every path that changed after `base_rev`, and any existing path that would collide (a path cannot be both a file and a directory). |
| 400 | `invalid_json`, `invalid_path`, `invalid_hash`, `invalid_idempotency_key`, `invalid_text` (a NUL in `author` or `message`), `empty_change`, `too_many_ops` (above 10,000), `duplicate_path`, `path_collision` (the change puts a file below another file it puts), `blob_not_uploaded` (with `hashes`), `base_rev_above_head`, `delete_of_missing_file` (with `paths`) |
| 422 `idempotency_key_reused` | The key was used for a different change. |
| 503 `queue_full` or `outcome_unknown` | Retry with the same key. |

A path is UTF-8, `/`-separated and relative, with no empty, `.`, `..` or `.shunya` segment, no backslash and no control character, at most 4096 bytes and 255 bytes per segment. Within a change, deletes apply before puts, so deleting `a` and putting `a/b` is valid.

### Reading

Every read is of one revision. `rev` (or `to`) defaults to head, and the reply names the revision used, so a client can pin it for later pages. A revision above head is 400 `rev_above_head`. Pages end when there is no `next_cursor` (or `next_before`); a cursor only works with the query that produced it.

| Request | Reply |
|---|---|
| `GET /v1/tree?path=&rev=&recursive=&limit=&cursor=` | `{"rev", "entries": [{"path", "kind": "file"/"dir", "hash", "size"}], "next_cursor"}`: the children of a directory (`path` empty for the root), everything below it with `recursive=true`, or the single entry if `path` is a file. 404 if `path` does not exist at `rev`. `limit` defaults to 1000, at most 10,000. |
| `GET /v1/diff?from=&to=&prefix=&limit=&cursor=` | `{"from", "to", "entries": [{"path", "hash", "size"}], "next_cursor"}`: each file that changed in `(from, to]` below any `prefix` (repeatable; none means everything), with its state at `to`. `hash` is null if the file is gone. A prefix matches the path itself and below, never a sibling: `src` does not match `src-old`. |
| `GET /v1/log?path=&before=&limit=` | `{"rev", "entries": [{"rev", "base_rev", "author", "message", "time", "paths"}], "next_before"}`: changes newest first, below `before`, optionally only those touching `path` or anything below it. `limit` defaults to 100, at most 1000. |

Each server process has one committer that takes changes from a bounded queue and commits several per Postgres transaction. The transaction locks the single `head` row, so several server processes can share one database and still produce gapless revisions in one order.

## CLI

`cargo install --path crates/cli` installs `shunya`. A workspace holds only the paths you ask for, all at one revision:

```sh
shunya init http://127.0.0.1:7420 work   # empty workspace at the current head
cd work
shunya add src/payments docs/api.md      # fetch these, at the workspace's revision
shunya status                            # A, M and D within tracked paths
shunya commit -m "Fix rounding"          # upload new contents, submit one change
shunya log src/payments
```

`status`, `commit` and `log` take `--json`. Every command exits non-zero on failure.

State lives in `.shunya/state.json`. Before sending a change, `commit` saves it in `.shunya/pending.json`; if the outcome is unknown (timeout, crash, 503), the next command resends exactly that change first, so it never commits twice. On a conflict it prints the paths and leaves the workspace as it was. After a commit it moves the workspace to the new revision, fetching what others changed in tracked paths; if that would overwrite something local, it changes no files and asks for `shunya sync` (not built yet).
