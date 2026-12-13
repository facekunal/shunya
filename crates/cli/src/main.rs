//! `shunya`: check out chosen paths from a Shunya server, see what changed, commit.

mod client;
mod workspace;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, bail};
use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};
use shunya_api::{ChangeRequest, ErrorResponse, MAX_OPS, Op, is_under};

use crate::client::{Client, Submitted};
use crate::workspace::{Local, Pending, THEIRS, Workspace, read_file};

/// Client for Shunya, a centralised version control system.
#[derive(Parser)]
#[command(name = "shunya", version)]
struct Cli {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create an empty workspace pinned to the server's current head. Downloads nothing.
    Init {
        /// Server URL, such as http://127.0.0.1:7420.
        server: String,
        /// Directory for the workspace (default: the current directory).
        dir: Option<PathBuf>,
    },
    /// Fetch files or directories at the workspace's revision, and track them.
    Add {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Show added, modified and deleted files within tracked paths.
    Status,
    /// Upload new contents and submit all local changes as one change.
    Commit {
        #[arg(short, long)]
        message: String,
        /// Author name (default: $SHUNYA_AUTHOR, then $USER).
        #[arg(long)]
        author: Option<String>,
    },
    /// Bring tracked paths up to the server's head. Never discards local work: where a
    /// file changed both locally and upstream, keeps the local file, saves the upstream
    /// version as `<path>.shunya-theirs` and marks the path conflicted.
    Sync,
    /// Mark conflicted paths (or every conflict below a directory) as resolved, keeping
    /// what is on disk now, and delete their `.shunya-theirs` copies.
    Resolve {
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Show changes, newest first, optionally only those touching a path.
    Log {
        path: Option<String>,
        /// How many changes to show.
        #[arg(short = 'n', long, default_value_t = 20)]
        limit: u64,
    },
}

/// A failure that has already been described on the output.
#[derive(Debug)]
struct Reported;

impl std::fmt::Display for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("reported")
    }
}

impl std::error::Error for Reported {}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let json = cli.json;
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if error.downcast_ref::<Reported>().is_none() {
                fail(&error, json);
            }
            ExitCode::FAILURE
        }
    }
}

fn fail(error: &anyhow::Error, json: bool) {
    if json {
        println!("{}", json!({"ok": false, "error": format!("{error:#}")}));
    } else {
        eprintln!("error: {error:#}");
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Command::Init { server, dir } => init(&server, dir, cli.json),
        Command::Add { paths } => {
            let (mut ws, client) = open(cli.json)?;
            add(&mut ws, &client, &paths, cli.json)
        }
        Command::Status => {
            let (ws, _) = open(cli.json)?;
            status(&ws, cli.json)
        }
        Command::Commit { message, author } => commit(message, author, cli.json),
        Command::Sync => {
            let (mut ws, client) = open(cli.json)?;
            sync(&mut ws, &client, cli.json)
        }
        Command::Resolve { paths } => {
            let (mut ws, _) = open(cli.json)?;
            resolve(&mut ws, &paths, cli.json)
        }
        Command::Log { path, limit } => {
            let (ws, client) = open(cli.json)?;
            let path = match path {
                Some(path) => ws.repo_path(&path)?,
                None => String::new(),
            };
            log(&client, &path, limit, cli.json)
        }
    }
}

/// Opens the workspace and, before anything else, settles a change whose outcome is unknown.
fn open(json: bool) -> anyhow::Result<(Workspace, Client)> {
    let mut ws = Workspace::find()?;
    let client = Client::new(&ws.state.server)?;
    if let Some(pending) = ws.pending()? {
        let settled = settle(&mut ws, &client, pending)?;
        if !json {
            eprintln!("{}", settled.describe(&ws));
        }
    }
    Ok((ws, client))
}

fn init(server: &str, dir: Option<PathBuf>, json: bool) -> anyhow::Result<()> {
    let client = Client::new(server)?;
    let head = client.head()?;
    let dir = dir.unwrap_or_else(|| PathBuf::from("."));
    let ws = Workspace::create(&dir, server, head)?;
    if json {
        println!("{}", json!({"ok": true, "root": ws.root, "base_rev": head}));
    } else {
        println!(
            "Initialized an empty workspace in {} at revision {head}",
            ws.root.display()
        );
    }
    Ok(())
}

fn refuse_if_out_of_sync(ws: &Workspace) -> anyhow::Result<()> {
    if let Some(rev) = ws.state.needs_sync {
        bail!(
            "revision {rev} was committed from this workspace, but local edits kept it at \
             revision {}; run `shunya sync` first",
            ws.state.base_rev
        );
    }
    Ok(())
}

fn add(ws: &mut Workspace, client: &Client, typed: &[String], json: bool) -> anyhow::Result<()> {
    refuse_if_out_of_sync(ws)?;
    let mut paths = Vec::new();
    for typed in typed {
        paths.push(ws.repo_path(typed)?);
    }
    let rev = ws.state.base_rev;
    // Everything is listed, checked and downloaded before the first file is written.
    let mut plan: Vec<(String, String)> = Vec::new();
    let mut new_roots: Vec<String> = Vec::new();
    for path in &paths {
        if ws.state.is_tracked(path) || new_roots.iter().any(|r| is_under(path, r)) {
            continue;
        }
        // Not found is fine: the path is tracked, ready for new files.
        let files = client.files_below(path, rev)?.unwrap_or_default();
        for file in files {
            let hash = file
                .hash
                .context("the server listed a file without a hash")?;
            ws.check_repo_path(&file.path)?;
            if !is_under(&file.path, path) {
                bail!("the server listed {} outside {path}", file.path);
            }
            plan.push((file.path, hash));
        }
        new_roots.retain(|r| !is_under(r, path));
        new_roots.push(path.clone());
    }
    plan.sort();
    plan.dedup();
    let mut writes = Vec::new();
    for (path, hash) in &plan {
        match ws.local(path)? {
            Local::Absent => writes.push((path.clone(), hash.clone())),
            Local::File(local) if &local == hash => {}
            _ => bail!("{path} exists locally with other contents; move it away first"),
        }
    }
    ws.check_case(
        ws.state
            .files
            .keys()
            .cloned()
            .chain(plan.iter().map(|(p, _)| p.clone())),
    )?;
    let mut staged = Vec::new();
    for (path, hash) in &writes {
        staged.push((path.clone(), ws.stage(&client.download(hash)?)?));
    }
    for (path, temp) in staged {
        ws.install(temp, &path)?;
    }
    for root in &new_roots {
        ws.state.tracked.retain(|t| !is_under(t, root));
        ws.state.tracked.insert(root.clone());
    }
    ws.state.files.extend(plan.iter().cloned());
    ws.save()?;
    if json {
        println!(
            "{}",
            json!({"ok": true, "base_rev": rev, "tracked": new_roots, "files": plan.len()})
        );
    } else {
        for root in &new_roots {
            let count = plan.iter().filter(|(p, _)| is_under(p, root)).count();
            let shown = if root.is_empty() { "." } else { root };
            println!("Tracking {shown}: {count} files at revision {rev}");
        }
    }
    Ok(())
}

#[derive(Debug, Default, Serialize)]
struct Changes {
    added: Vec<String>,
    modified: Vec<String>,
    deleted: Vec<String>,
    /// Local names that cannot be committed.
    invalid: Vec<String>,
}

impl Changes {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.modified.is_empty() && self.deleted.is_empty()
    }
}

/// Compares tracked paths on disk with their state at `base_rev`.
fn changes(ws: &Workspace) -> anyhow::Result<Changes> {
    let mut changes = Changes::default();
    let mut local_files = BTreeSet::new();
    for tracked in &ws.state.tracked {
        let (files, invalid) = ws.walk(tracked)?;
        local_files.extend(files);
        changes.invalid.extend(invalid);
    }
    for path in &local_files {
        match ws.state.files.get(path) {
            None => changes.added.push(path.clone()),
            Some(hash) => {
                if ws.local(path)? != Local::File(hash.clone()) {
                    changes.modified.push(path.clone());
                }
            }
        }
    }
    for path in ws.state.files.keys() {
        if !local_files.contains(path) {
            changes.deleted.push(path.clone());
        }
    }
    Ok(changes)
}

fn status(ws: &Workspace, json: bool) -> anyhow::Result<()> {
    let changes = changes(ws)?;
    if json {
        println!(
            "{}",
            json!({
                "ok": true,
                "base_rev": ws.state.base_rev,
                "tracked": ws.state.tracked,
                "added": changes.added,
                "modified": changes.modified,
                "deleted": changes.deleted,
                "invalid": changes.invalid,
                "needs_sync": ws.state.needs_sync,
                "conflicted": ws.state.conflicts.keys().collect::<Vec<_>>(),
            })
        );
        return Ok(());
    }
    println!("At revision {}", ws.state.base_rev);
    if let Some(rev) = ws.state.needs_sync {
        println!("Revision {rev} was committed from here; run `shunya sync` to move to it");
    }
    for (mark, paths) in [
        ("A", &changes.added),
        ("M", &changes.modified),
        ("D", &changes.deleted),
    ] {
        for path in paths {
            println!("{mark} {path}");
        }
    }
    for path in &changes.invalid {
        println!("! {path} (cannot be committed: not a valid path)");
    }
    for (path, theirs) in &ws.state.conflicts {
        match theirs {
            Some(theirs) => println!("C {path} (upstream version in {theirs})"),
            None => println!("C {path} (deleted upstream)"),
        }
    }
    if !ws.state.conflicts.is_empty() {
        println!("Resolve conflicts with `shunya resolve <path>` before committing");
    }
    if changes.is_empty() {
        println!("No changes");
    }
    Ok(())
}

/// How a change whose outcome was unknown turned out.
struct Settled {
    rev: u64,
    /// Whether the workspace moved to `rev`.
    synced: bool,
}

impl Settled {
    fn describe(&self, ws: &Workspace) -> String {
        if self.synced {
            format!("Committed revision {}", self.rev)
        } else {
            format!(
                "Committed revision {}. Files that others changed since revision {} have local \
                 edits, so no files were updated and the workspace stays at revision {}; run \
                 `shunya sync`.",
                self.rev, ws.state.base_rev, ws.state.base_rev
            )
        }
    }
}

/// Sends a saved change, and settles it: on success moves the workspace on, on a
/// rejection forgets it. Fails if it was rejected or its outcome is still unknown.
fn settle(ws: &mut Workspace, client: &Client, pending: Pending) -> anyhow::Result<Settled> {
    match client.submit(&pending.request) {
        Submitted::Committed(rev) => {
            let synced = finish_commit(ws, client, &pending.request, rev)?;
            ws.clear_pending()?;
            Ok(Settled { rev, synced })
        }
        Submitted::Rejected(status, body) => {
            ws.clear_pending()?;
            bail!(
                "the commit was rejected, and the workspace is unchanged: {}",
                describe_rejection(status, &body)
            )
        }
        Submitted::Unknown(reason) => bail!(
            "the commit's outcome is unknown ({reason}); run any shunya command in this \
             workspace to retry it"
        ),
    }
}

fn describe_rejection(status: reqwest::StatusCode, body: &ErrorResponse) -> String {
    if !body.conflicts.is_empty() {
        let paths: Vec<String> = body
            .conflicts
            .iter()
            .map(|c| format!("\n  {} (changed in revision {})", c.path, c.changed_rev))
            .collect();
        return format!("conflict with paths changed by others:{}", paths.concat());
    }
    let mut text = format!("{} {}", status.as_u16(), body.error);
    if !body.message.is_empty() {
        text.push_str(&format!(": {}", body.message));
    }
    for item in body.paths.iter().chain(&body.hashes) {
        text.push_str(&format!("\n  {item}"));
    }
    text
}

fn default_author() -> String {
    std::env::var("SHUNYA_AUTHOR")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "unknown".to_owned())
}

fn commit(message: String, author: Option<String>, json: bool) -> anyhow::Result<()> {
    let mut ws = Workspace::find()?;
    let client = Client::new(&ws.state.server)?;
    // A change whose outcome is unknown goes first, unchanged.
    let settled = match ws.pending()? {
        Some(pending) => Some(settle(&mut ws, &client, pending)?),
        None => None,
    };
    if let Some(settled) = &settled
        && !json
    {
        eprintln!("{}", settled.describe(&ws));
    }
    refuse_if_out_of_sync(&ws)?;
    if !ws.state.conflicts.is_empty() {
        let paths: Vec<&str> = ws.state.conflicts.keys().map(String::as_str).collect();
        bail!(
            "these paths are conflicted; settle them and run `shunya resolve <path>`:\n  {}",
            paths.join("\n  ")
        );
    }
    let changes = changes(&ws)?;
    if changes.is_empty() {
        if let Some(settled) = settled {
            // This run finished the commit an earlier run started.
            return report_commit(&ws, settled.rev, settled.synced, json);
        }
        bail!("nothing to commit");
    }
    if !changes.invalid.is_empty() {
        bail!(
            "cannot commit files whose names are not valid paths:\n  {}",
            changes.invalid.join("\n  ")
        );
    }
    let count = changes.added.len() + changes.modified.len() + changes.deleted.len();
    if count > MAX_OPS {
        bail!("{count} changed files; a commit may have at most {MAX_OPS}");
    }

    let mut ops = Vec::new();
    for path in changes.added.iter().chain(&changes.modified) {
        let (_, hash) = read_file(&ws.disk_path(path))?;
        ops.push(Op::Put {
            path: path.clone(),
            hash,
        });
    }
    for path in &changes.deleted {
        ops.push(Op::Delete { path: path.clone() });
    }
    ops.sort_by(|a, b| a.path().cmp(b.path()));
    upload_missing(&ws, &client, &ops)?;

    let pending = Pending {
        request: ChangeRequest {
            base_rev: ws.state.base_rev,
            idempotency_key: uuid::Uuid::new_v4().to_string(),
            author: author.unwrap_or_else(default_author),
            message,
            ops,
        },
    };
    // Saved before sending: if the outcome is lost, the next run resends exactly this.
    ws.save_pending(&pending)?;
    let settled = settle(&mut ws, &client, pending).map_err(|error| {
        fail(&error, json);
        anyhow::Error::new(Reported)
    })?;
    report_commit(&ws, settled.rev, settled.synced, json)
}

fn upload_missing(ws: &Workspace, client: &Client, ops: &[Op]) -> anyhow::Result<()> {
    let mut by_hash: BTreeMap<&str, &str> = BTreeMap::new();
    for op in ops {
        if let Op::Put { path, hash } = op {
            by_hash.entry(hash).or_insert(path);
        }
    }
    let hashes: Vec<String> = by_hash.keys().map(|h| h.to_string()).collect();
    for hash in client.missing(&hashes)? {
        let path = by_hash[hash.as_str()];
        let (bytes, actual) = read_file(&ws.disk_path(path))?;
        if actual != hash {
            bail!("{path} changed during the commit; run it again");
        }
        client.upload(&hash, bytes)?;
    }
    Ok(())
}

fn report_commit(ws: &Workspace, rev: u64, synced: bool, json: bool) -> anyhow::Result<()> {
    if json {
        println!(
            "{}",
            json!({"ok": true, "rev": rev, "base_rev": ws.state.base_rev, "needs_sync": !synced})
        );
    } else {
        println!("{}", Settled { rev, synced }.describe(ws));
    }
    Ok(())
}

/// After `request` committed as `rev`, moves the workspace to `rev`. The change's own
/// files are already in place; other tracked files that changed in between are updated.
/// If any of those has local edits, changes no files and returns false.
fn finish_commit(
    ws: &mut Workspace,
    client: &Client,
    request: &ChangeRequest,
    rev: u64,
) -> anyhow::Result<bool> {
    if ws.state.base_rev >= rev {
        // Already moved, by an earlier run that stopped before forgetting the change.
        return Ok(true);
    }
    let ours: BTreeMap<&str, Option<&str>> = request
        .ops
        .iter()
        .map(|op| match op {
            Op::Put { path, hash } => (path.as_str(), Some(hash.as_str())),
            Op::Delete { path } => (path.as_str(), None),
        })
        .collect();
    let diff = if ws.state.tracked.is_empty() {
        Vec::new()
    } else if ws.state.tracked.contains("") {
        client.diff(ws.state.base_rev, rev, &[])?
    } else {
        let prefixes: Vec<String> = ws.state.tracked.iter().cloned().collect();
        client.diff(ws.state.base_rev, rev, &prefixes)?
    };

    let mut files = ws.state.files.clone();
    let mut writes = Vec::new();
    let mut deletes = Vec::new();
    let mut blocked = false;
    for entry in &diff {
        let path = entry.path.as_str();
        if !ws.state.is_tracked(path) {
            continue;
        }
        if !ours.contains_key(path) {
            let local = match ws.local(path)? {
                Local::File(hash) => Some(hash),
                Local::Absent => None,
                // A directory or symlink in the way counts as a local edit.
                Local::Other => Some(String::new()),
            };
            if local == entry.hash {
                // Already in place, perhaps from an interrupted earlier run.
            } else if local.as_ref() == files.get(path) {
                ws.check_repo_path(path)?;
                match &entry.hash {
                    Some(hash) => writes.push((path.to_owned(), hash.clone())),
                    None => deletes.push(path.to_owned()),
                }
            } else {
                blocked = true;
            }
        }
        match &entry.hash {
            Some(hash) => files.insert(entry.path.clone(), hash.clone()),
            None => files.remove(path),
        };
    }
    if !blocked {
        blocked = ws.check_case(files.keys().cloned()).is_err();
    }
    if blocked {
        ws.state.needs_sync = Some(rev);
        ws.save()?;
        return Ok(false);
    }

    let mut staged = Vec::new();
    for (path, hash) in &writes {
        staged.push((path.clone(), ws.stage(&client.download(hash)?)?));
    }
    for path in &deletes {
        let keep = ws
            .state
            .tracked
            .iter()
            .find(|t| is_under(path, t))
            .cloned()
            .unwrap_or_default();
        ws.remove(path, &keep)?;
    }
    for (path, temp) in staged {
        ws.install(temp, &path)?;
    }
    // The change's own paths, even if the diff missed one.
    for (path, hash) in ours {
        match hash {
            Some(hash) => files.insert(path.to_owned(), hash.to_owned()),
            None => files.remove(path),
        };
    }
    ws.state.files = files;
    ws.state.base_rev = rev;
    ws.state.needs_sync = None;
    ws.save()?;
    Ok(true)
}

/// What `sync` does with one path that changed upstream.
enum Plan {
    /// Already as upstream has it.
    Clean,
    /// No local change: take upstream's version (`None` deletes).
    Apply(Option<String>),
    /// Changed on both sides: keep the local file; save upstream's version (if any) at
    /// the given path.
    Conflict(Option<(String, String)>),
}

/// Where the upstream side of a conflict on `path` is saved: `<path>.shunya-theirs`, or,
/// if a local file stands where upstream has a directory, that file's name plus the
/// suffix, with the rest of the path below it.
fn theirs_path(ws: &Workspace, path: &str) -> String {
    match ws.blocking_ancestor(path) {
        Some(ancestor) => format!("{ancestor}{THEIRS}{}", &path[ancestor.len()..]),
        None => format!("{path}{THEIRS}"),
    }
}

/// Moves the workspace to the server's head. Everything is planned and downloaded before
/// the first file is touched, a local file is re-read just before it is replaced, and the
/// state is saved last, so a sync stopped partway can simply be run again.
fn sync(ws: &mut Workspace, client: &Client, json: bool) -> anyhow::Result<()> {
    let from = ws.state.base_rev;
    let to = client.head()?;
    if to < from {
        bail!("the server's head ({to}) is behind this workspace ({from})");
    }
    let diff = if ws.state.tracked.is_empty() || to == from {
        Vec::new()
    } else if ws.state.tracked.contains("") {
        client.diff(from, to, &[])?
    } else {
        let prefixes: Vec<String> = ws.state.tracked.iter().cloned().collect();
        client.diff(from, to, &prefixes)?
    };

    let mut files = ws.state.files.clone();
    let mut plans: Vec<(String, Option<String>, Plan)> = Vec::new();
    for entry in diff {
        if !ws.state.is_tracked(&entry.path) {
            continue;
        }
        ws.check_repo_path(&entry.path)?;
        let local = match ws.local(&entry.path)? {
            Local::File(hash) => Some(hash),
            Local::Absent => None,
            // A directory or symlink in the way counts as a local change.
            Local::Other => Some(String::new()),
        };
        let base = files.get(&entry.path).cloned();
        let plan = if local == entry.hash {
            Plan::Clean
        } else if local == base && !ws.state.conflicts.contains_key(&entry.path) {
            Plan::Apply(entry.hash.clone())
        } else {
            Plan::Conflict(None)
        };
        match &entry.hash {
            Some(hash) => files.insert(entry.path.clone(), hash.clone()),
            None => files.remove(&entry.path),
        };
        plans.push((entry.path, base, plan));
    }
    // A put can still be blocked by a local file where upstream now has a directory,
    // unless that file is one this sync deletes.
    let deleted: BTreeSet<String> = plans
        .iter()
        .filter(|(_, _, plan)| matches!(plan, Plan::Apply(None)))
        .map(|(path, _, _)| path.clone())
        .collect();
    for (path, base, plan) in &mut plans {
        match plan {
            Plan::Apply(Some(_)) => {
                if let Some(ancestor) = ws.blocking_ancestor(path)
                    && !deleted.contains(&ancestor)
                {
                    *plan = Plan::Conflict(None);
                }
            }
            // Upstream turned a directory into a file. The local directory is no local
            // change if it holds only files this sync deletes.
            Plan::Conflict(None)
                if base.is_none()
                    && files.contains_key(path.as_str())
                    && !ws.state.conflicts.contains_key(path.as_str())
                    && ws.is_dir_of(path, &deleted) =>
            {
                *plan = Plan::Apply(files.get(path.as_str()).cloned());
            }
            _ => {}
        }
    }
    for (path, _, plan) in &mut plans {
        if let Plan::Conflict(save) = plan
            && let Some(hash) = files.get(path.as_str())
        {
            *save = Some((theirs_path(ws, path), hash.clone()));
        }
    }
    ws.check_case(files.keys().cloned())?;

    // Download everything first.
    let mut staged = BTreeMap::new();
    for (_, _, plan) in &plans {
        let hash = match plan {
            Plan::Apply(Some(hash)) | Plan::Conflict(Some((_, hash))) => hash,
            _ => continue,
        };
        if !staged.contains_key(hash) {
            staged.insert(hash.clone(), client.download(hash)?);
        }
    }
    // Checks, just before a file is replaced or deleted, that it still has no local change.
    let unchanged = |ws: &Workspace, path: &str, base: &Option<String>| -> anyhow::Result<()> {
        let local = match ws.local(path)? {
            Local::File(hash) => Some(hash),
            Local::Absent => None,
            Local::Other => Some(String::new()),
        };
        if &local != base {
            bail!("{path} changed during the sync; nothing of yours was overwritten, run it again");
        }
        Ok(())
    };
    let mut updated = Vec::new();
    for (path, base, plan) in &plans {
        if let Plan::Apply(None) = plan {
            unchanged(ws, path, base)?;
            let keep = ws
                .state
                .tracked
                .iter()
                .find(|t| is_under(path, t))
                .cloned()
                .unwrap_or_default();
            ws.remove(path, &keep)?;
            updated.push(path.clone());
        }
    }
    for (path, base, plan) in &plans {
        if let Plan::Apply(Some(hash)) = plan {
            unchanged(ws, path, base)?;
            ws.install(ws.stage(&staged[hash])?, path)?;
            updated.push(path.clone());
        }
    }
    let mut conflicts = ws.state.conflicts.clone();
    for (path, _, plan) in &plans {
        match plan {
            Plan::Conflict(save) => {
                // An older copy from an earlier sync is replaced by this one.
                if let Some(Some(old)) = conflicts.get(path)
                    && save.as_ref().is_none_or(|(new, _)| new != old)
                {
                    ws.remove_theirs(old)?;
                }
                if let Some((theirs, hash)) = save {
                    ws.install(ws.stage(&staged[hash])?, theirs)?;
                }
                conflicts.insert(path.clone(), save.as_ref().map(|(t, _)| t.clone()));
            }
            Plan::Clean => {
                // Local now matches upstream, so there is nothing left to resolve.
                if let Some(Some(old)) = conflicts.remove(path) {
                    ws.remove_theirs(&old)?;
                }
            }
            Plan::Apply(_) => {}
        }
    }
    updated.sort();
    ws.state.files = files;
    ws.state.base_rev = to;
    ws.state.needs_sync = None;
    ws.state.conflicts = conflicts;
    ws.save()?;

    let new_conflicts: Vec<&String> = plans
        .iter()
        .filter(|(_, _, plan)| matches!(plan, Plan::Conflict(_)))
        .map(|(path, _, _)| path)
        .collect();
    if json {
        println!(
            "{}",
            json!({
                "ok": true,
                "from": from,
                "rev": to,
                "updated": updated,
                "conflicted": ws.state.conflicts.keys().collect::<Vec<_>>(),
            })
        );
        return Ok(());
    }
    println!("Synced from revision {from} to {to}");
    for path in &updated {
        println!("U {path}");
    }
    for path in new_conflicts {
        match &ws.state.conflicts[path] {
            Some(theirs) => println!("C {path} (upstream version saved as {theirs})"),
            None => println!("C {path} (deleted upstream; your version is kept)"),
        }
    }
    if !ws.state.conflicts.is_empty() {
        println!(
            "{} conflicted path(s): settle each, then run `shunya resolve <path>`",
            ws.state.conflicts.len()
        );
    }
    Ok(())
}

fn resolve(ws: &mut Workspace, typed: &[String], json: bool) -> anyhow::Result<()> {
    let mut chosen = BTreeSet::new();
    for typed in typed {
        let path = ws.repo_path(typed)?;
        let below: Vec<String> = ws
            .state
            .conflicts
            .keys()
            .filter(|c| is_under(c, &path))
            .cloned()
            .collect();
        if below.is_empty() {
            bail!("{typed} is not conflicted");
        }
        chosen.extend(below);
    }
    for path in &chosen {
        if let Some(Some(theirs)) = ws.state.conflicts.get(path) {
            ws.remove_theirs(theirs)?;
        }
    }
    // Saved once all copies are gone: a resolve stopped partway can be run again.
    for path in &chosen {
        ws.state.conflicts.remove(path);
    }
    ws.save()?;
    if json {
        println!(
            "{}",
            json!({"ok": true, "resolved": chosen, "conflicted": ws.state.conflicts.keys().collect::<Vec<_>>()})
        );
    } else {
        for path in &chosen {
            println!("Resolved {path}");
        }
    }
    Ok(())
}

fn log(client: &Client, path: &str, limit: u64, json: bool) -> anyhow::Result<()> {
    let log = client.log(path, limit.clamp(1, 1000))?;
    if json {
        let mut value: Value = serde_json::to_value(&log)?;
        value["ok"] = json!(true);
        println!("{value}");
        return Ok(());
    }
    for entry in &log.entries {
        println!("r{}  {}  {}", entry.rev, entry.time, entry.author);
        for line in entry.message.lines() {
            println!("    {line}");
        }
        for path in &entry.paths {
            println!("    {path}");
        }
        println!();
    }
    Ok(())
}
