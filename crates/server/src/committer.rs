//! The committer: one task per server process that takes changes from the queue and
//! commits them in order, several per Postgres transaction (group commit).
//!
//! Every transaction first locks the `head` row, so that changes from all server
//! processes sharing the database get gapless revisions in one order. Within a batch,
//! changes are evaluated in queue order, each seeing the ones before it. A rejected
//! change takes no revision and does not fail the batch. Replies go out only after the
//! transaction has committed; if it fails, every change in it gets no reply, which the
//! request handler reports as an unknown outcome.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use shunya_api::{Conflict, ancestors, change_errors};
use sqlx::{PgConnection, PgPool};
use tokio::sync::mpsc;

use crate::changes::{CheckedChange, Outcome, Queued};
use crate::error::ApiError;

/// `valid_to` of an entry that is still current.
pub const CURRENT: i64 = i64::MAX;

/// Most changes in one transaction.
const MAX_BATCH_CHANGES: usize = 256;
/// Most operations in one transaction, unless a single change has more.
const MAX_BATCH_OPS: usize = 20_000;

/// Runs until every sender of the queue is gone.
pub async fn run(pool: PgPool, mut queue: mpsc::Receiver<Queued>) {
    while let Some(first) = queue.recv().await {
        let mut ops = first.change.ops.len();
        let mut batch = vec![first];
        // Take what is already waiting, but never wait to fill a batch.
        while batch.len() < MAX_BATCH_CHANGES && ops < MAX_BATCH_OPS {
            match queue.try_recv() {
                Ok(next) => {
                    ops += next.change.ops.len();
                    batch.push(next);
                }
                Err(_) => break,
            }
        }
        commit_batch(&pool, batch).await;
    }
}

async fn commit_batch(pool: &PgPool, batch: Vec<Queued>) {
    let (changes, replies): (Vec<_>, Vec<_>) =
        batch.into_iter().map(|q| (q.change, q.reply)).unzip();
    match evaluate_batch(pool, &changes).await {
        Ok(outcomes) => {
            for (reply, outcome) in replies.into_iter().zip(outcomes) {
                // The client may have gone away; the change is committed regardless.
                let _ = reply.send(outcome);
            }
        }
        Err(error) => {
            // Dropping the replies tells every waiting request that the outcome is
            // unknown: the commit may or may not have happened.
            tracing::error!(%error, changes = changes.len(), "commit batch failed");
        }
    }
}

async fn evaluate_batch(
    pool: &PgPool,
    changes: &[CheckedChange],
) -> Result<Vec<Outcome>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let head: i64 = sqlx::query_scalar("SELECT rev FROM head FOR UPDATE")
        .fetch_one(&mut *tx)
        .await?;
    let mut rev = head;
    let mut outcomes = Vec::with_capacity(changes.len());
    for change in changes {
        outcomes.push(evaluate(&mut tx, change, &mut rev).await?);
    }
    if rev != head {
        sqlx::query("UPDATE head SET rev = $1")
            .bind(rev)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(outcomes)
}

/// Decides one change against the current state, `head`, and applies it if it merges.
async fn evaluate(
    tx: &mut PgConnection,
    change: &CheckedChange,
    head: &mut i64,
) -> Result<Outcome, sqlx::Error> {
    // Idempotency first. This runs under the head lock, so no other process can be
    // inserting the same key.
    let previous: Option<(i64, Vec<u8>)> =
        sqlx::query_as("SELECT rev, request_digest FROM changes WHERE idempotency_key = $1")
            .bind(&change.idempotency_key)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some((rev, digest)) = previous {
        return Ok(if digest == change.digest {
            Outcome::Committed(rev)
        } else {
            Outcome::KeyReused
        });
    }
    if change.base_rev > *head {
        return Ok(Outcome::Rejected(ApiError::bad_request(
            change_errors::BASE_REV_ABOVE_HEAD,
            format!("base_rev {} is above head {}", change.base_rev, *head),
        )));
    }

    let paths: Vec<&str> = change.ops.iter().map(|op| op.path.as_str()).collect();
    let puts: Vec<&str> = change
        .ops
        .iter()
        .filter(|op| op.put.is_some())
        .map(|op| op.path.as_str())
        .collect();
    let deletes: HashSet<&str> = change
        .ops
        .iter()
        .filter(|op| op.put.is_none())
        .map(|op| op.path.as_str())
        .collect();

    // Conflicts: touched paths that changed after base_rev.
    let mut conflicts: BTreeMap<String, i64> = sqlx::query_as(
        "SELECT path, changed_rev FROM path_changes
         WHERE path = ANY($1::text[]) AND changed_rev > $2",
    )
    .bind(&paths)
    .bind(change.base_rev)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();

    // Collisions on the resulting tree, with the change's deletes applied first.
    // A put below a current file that the change does not delete:
    let put_ancestors: Vec<&str> = puts
        .iter()
        .flat_map(|p| ancestors(p))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let ancestor_files: Vec<(String, i64)> = sqlx::query_as(
        "SELECT t.path, p.changed_rev FROM tree_entries t JOIN path_changes p ON p.path = t.path
         WHERE t.valid_to = $2 AND t.kind = 'file' AND t.path = ANY($1::text[])",
    )
    .bind(&put_ancestors)
    .bind(CURRENT)
    .fetch_all(&mut *tx)
    .await?;
    for (path, changed_rev) in ancestor_files {
        if !deletes.contains(path.as_str()) {
            conflicts.insert(path, changed_rev);
        }
    }
    // A put on a current directory that still holds a file the change does not delete:
    let deleted: Vec<&str> = deletes.iter().copied().collect();
    let blocking_files: Vec<(String, i64)> = sqlx::query_as(
        r#"SELECT f.path, p.changed_rev
           FROM tree_entries d
           CROSS JOIN LATERAL (
               SELECT t.path FROM tree_entries t
               WHERE t.valid_to = $2 AND t.kind = 'file'
                 AND t.path >= d.path || '/' AND t.path < d.path || '0'
                 AND NOT (t.path = ANY($3::text[]))
               ORDER BY t.path
               LIMIT 1
           ) f
           JOIN path_changes p ON p.path = f.path
           WHERE d.valid_to = $2 AND d.kind = 'dir' AND d.path = ANY($1::text[])"#,
    )
    .bind(&puts)
    .bind(CURRENT)
    .bind(&deleted)
    .fetch_all(&mut *tx)
    .await?;
    conflicts.extend(blocking_files);

    if !conflicts.is_empty() {
        return Ok(Outcome::Conflict {
            head_rev: *head,
            conflicts: conflicts
                .into_iter()
                .map(|(path, changed_rev)| Conflict {
                    path,
                    changed_rev: changed_rev as u64,
                })
                .collect(),
        });
    }

    // With no conflict, every touched path is as it was at base_rev, so a delete must
    // name a current file.
    let existing: HashSet<String> = sqlx::query_scalar(
        "SELECT path FROM tree_entries
         WHERE valid_to = $2 AND kind = 'file' AND path = ANY($1::text[])",
    )
    .bind(&deleted)
    .bind(CURRENT)
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    let mut absent: Vec<String> = deletes
        .iter()
        .filter(|p| !existing.contains(**p))
        .map(|p| p.to_string())
        .collect();
    if !absent.is_empty() {
        absent.sort();
        return Ok(Outcome::Rejected(
            ApiError::bad_request(
                change_errors::DELETE_OF_MISSING_FILE,
                "cannot delete a file that did not exist at base_rev",
            )
            .with_paths(absent),
        ));
    }

    let rev = *head + 1;
    apply(tx, change, rev, &paths, &puts, &deleted).await?;
    *head = rev;
    Ok(Outcome::Committed(rev))
}

fn parent_and_name(path: &str) -> (&str, &str) {
    match path.rfind('/') {
        Some(cut) => (&path[..cut], &path[cut + 1..]),
        None => ("", path),
    }
}

async fn apply(
    tx: &mut PgConnection,
    change: &CheckedChange,
    rev: i64,
    paths: &[&str],
    puts: &[&str],
    deletes: &[&str],
) -> Result<(), sqlx::Error> {
    // 1. End the current version of every file the change replaces or deletes.
    sqlx::query(
        "UPDATE tree_entries SET valid_to = $2
         WHERE valid_to = $3 AND kind = 'file' AND path = ANY($1::text[])",
    )
    .bind(paths)
    .bind(rev)
    .bind(CURRENT)
    .execute(&mut *tx)
    .await?;

    // 2. End directories left empty by the deletes, deepest first. A directory above a
    //    put stays. A directory that a put turns into a file goes.
    let keep: HashSet<&str> = puts.iter().flat_map(|p| ancestors(p)).collect();
    let mut by_depth: BTreeMap<usize, BTreeSet<&str>> = BTreeMap::new();
    for dir in deletes.iter().flat_map(|p| ancestors(p)) {
        if !keep.contains(dir) {
            by_depth
                .entry(dir.matches('/').count())
                .or_default()
                .insert(dir);
        }
    }
    for dirs in by_depth.values().rev() {
        let dirs: Vec<&str> = dirs.iter().copied().collect();
        sqlx::query(
            "UPDATE tree_entries d SET valid_to = $2
             WHERE d.valid_to = $3 AND d.kind = 'dir' AND d.path = ANY($1::text[])
               AND NOT EXISTS (
                   SELECT 1 FROM tree_entries c WHERE c.valid_to = $3 AND c.parent = d.path
               )",
        )
        .bind(&dirs)
        .bind(rev)
        .bind(CURRENT)
        .execute(&mut *tx)
        .await?;
    }

    // 3. The new files.
    let mut parents = Vec::with_capacity(puts.len());
    let mut names = Vec::with_capacity(puts.len());
    let mut hashes = Vec::with_capacity(puts.len());
    let mut sizes = Vec::with_capacity(puts.len());
    let blobs: HashMap<&str, _> = change
        .ops
        .iter()
        .filter_map(|op| op.put.as_ref().map(|blob| (op.path.as_str(), blob)))
        .collect();
    for path in puts {
        let (parent, name) = parent_and_name(path);
        parents.push(parent);
        names.push(name);
        hashes.push(blobs[path].hash.as_str());
        sizes.push(blobs[path].size);
    }
    sqlx::query(
        "INSERT INTO tree_entries (path, parent, name, kind, hash, size, valid_from)
         SELECT path, parent, name, 'file', hash, size, $6
         FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::int8[])
             AS u(path, parent, name, hash, size)",
    )
    .bind(puts)
    .bind(&parents)
    .bind(&names)
    .bind(&hashes)
    .bind(&sizes)
    .bind(rev)
    .execute(&mut *tx)
    .await?;

    // 4. The directories above them, where missing.
    let new_dirs: Vec<&str> = keep
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (dir_parents, dir_names): (Vec<&str>, Vec<&str>) =
        new_dirs.iter().map(|d| parent_and_name(d)).unzip();
    sqlx::query(
        "INSERT INTO tree_entries (path, parent, name, kind, valid_from)
         SELECT path, parent, name, 'dir', $4
         FROM UNNEST($1::text[], $2::text[], $3::text[]) AS u(path, parent, name)
         ON CONFLICT (path) WHERE valid_to = 9223372036854775807 DO NOTHING",
    )
    .bind(&new_dirs)
    .bind(&dir_parents)
    .bind(&dir_names)
    .bind(rev)
    .execute(&mut *tx)
    .await?;

    // 5. History: per-path latest change, per-file and per-directory change lists.
    sqlx::query(
        "INSERT INTO path_changes (path, changed_rev) SELECT unnest($1::text[]), $2
         ON CONFLICT (path) DO UPDATE SET changed_rev = EXCLUDED.changed_rev",
    )
    .bind(paths)
    .bind(rev)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO change_files (path, rev) SELECT unnest($1::text[]), $2")
        .bind(paths)
        .bind(rev)
        .execute(&mut *tx)
        .await?;
    let touched_dirs: Vec<&str> = paths
        .iter()
        .flat_map(|p| ancestors(p))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    sqlx::query("INSERT INTO change_dirs (dir, rev) SELECT unnest($1::text[]), $2")
        .bind(&touched_dirs)
        .bind(rev)
        .execute(&mut *tx)
        .await?;

    sqlx::query(
        "INSERT INTO changes
             (rev, base_rev, author, message, committed_at, idempotency_key, request_digest, ops)
         VALUES ($1, $2, $3, $4, clock_timestamp(), $5, $6, $7::jsonb)",
    )
    .bind(rev)
    .bind(change.base_rev)
    .bind(&change.author)
    .bind(&change.message)
    .bind(&change.idempotency_key)
    .bind(&change.digest)
    .bind(&change.ops_json)
    .execute(&mut *tx)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_and_name_split_at_the_last_slash() {
        assert_eq!(parent_and_name("a/b/c"), ("a/b", "c"));
        assert_eq!(parent_and_name("top"), ("", "top"));
    }
}
