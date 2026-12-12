//! The workspace on disk: the `.shunya/` directory and the files it tracks.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use shunya_api::{ChangeRequest, MAX_BLOB_SIZE, check_path, is_under};

pub const DIR: &str = ".shunya";
const STATE: &str = "state.json";
const PENDING: &str = "pending.json";
const TMP: &str = "tmp";
/// Suffix of the file where `shunya sync` saves the upstream side of a conflict.
pub const THEIRS: &str = ".shunya-theirs";

/// Whether a path is, or is inside, a saved upstream copy (`<path>.shunya-theirs`).
pub fn is_theirs_copy(path: &str) -> bool {
    path.split('/').any(|segment| segment.ends_with(THEIRS))
}

/// What `.shunya/state.json` holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub server: String,
    /// Every tracked file is at this revision.
    pub base_rev: u64,
    /// Whether the file system treats `a` and `A` as one name.
    pub case_insensitive: bool,
    /// Tracked paths: files or directories, none below another. `""` is everything.
    pub tracked: BTreeSet<String>,
    /// Each tracked file's hash at `base_rev`.
    pub files: BTreeMap<String, String>,
    /// Set when a commit succeeded but the workspace could not move to its revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_sync: Option<u64>,
    /// Conflicted paths left by `shunya sync`, each with where the upstream version was
    /// saved (`None` if upstream deleted it). `commit` refuses until they are resolved.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub conflicts: BTreeMap<String, Option<String>>,
}

impl State {
    pub fn is_tracked(&self, path: &str) -> bool {
        self.tracked.iter().any(|t| is_under(path, t))
    }
}

/// A change sent, or about to be sent, whose outcome is not known yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub request: ChangeRequest,
}

pub struct Workspace {
    pub root: PathBuf,
    pub state: State,
}

/// A local file's state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Local {
    Absent,
    File(String),
    /// A directory, symlink or other non-file.
    Other,
}

impl Workspace {
    pub fn create(root: &Path, server: &str, base_rev: u64) -> anyhow::Result<Self> {
        fs::create_dir_all(root).with_context(|| format!("cannot create {}", root.display()))?;
        let root = root
            .canonicalize()
            .with_context(|| format!("cannot open {}", root.display()))?;
        let dir = root.join(DIR);
        if dir.exists() {
            bail!("{} is already a Shunya workspace", root.display());
        }
        fs::create_dir(&dir).with_context(|| format!("cannot create {}", dir.display()))?;
        fs::create_dir(dir.join(TMP))?;
        let case_insensitive = probe_case_insensitive(&dir)?;
        let workspace = Self {
            root,
            state: State {
                server: server.trim_end_matches('/').to_owned(),
                base_rev,
                case_insensitive,
                tracked: BTreeSet::new(),
                files: BTreeMap::new(),
                needs_sync: None,
                conflicts: BTreeMap::new(),
            },
        };
        workspace.save()?;
        Ok(workspace)
    }

    /// The workspace containing the current directory.
    pub fn find() -> anyhow::Result<Self> {
        let cwd = std::env::current_dir()?.canonicalize()?;
        let mut dir = cwd.as_path();
        loop {
            let state = dir.join(DIR).join(STATE);
            if state.is_file() {
                let state: State =
                    read_json(&state)?.with_context(|| format!("{} vanished", state.display()))?;
                return Ok(Self {
                    root: dir.to_owned(),
                    state,
                });
            }
            dir = match dir.parent() {
                Some(parent) => parent,
                None => bail!("not in a Shunya workspace (run `shunya init` first)"),
            };
        }
    }

    fn meta(&self, name: &str) -> PathBuf {
        self.root.join(DIR).join(name)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        write_atomically(&self.meta(STATE), &serde_json::to_vec_pretty(&self.state)?)
    }

    pub fn pending(&self) -> anyhow::Result<Option<Pending>> {
        read_json(&self.meta(PENDING))
    }

    pub fn save_pending(&self, pending: &Pending) -> anyhow::Result<()> {
        write_atomically(&self.meta(PENDING), &serde_json::to_vec_pretty(pending)?)
    }

    pub fn clear_pending(&self) -> anyhow::Result<()> {
        match fs::remove_file(self.meta(PENDING)) {
            Ok(()) => sync_dir(&self.root.join(DIR)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// The repository path for a path the user typed, relative to the current directory.
    pub fn repo_path(&self, typed: &str) -> anyhow::Result<String> {
        let cwd = std::env::current_dir()?.canonicalize()?;
        let mut parts: Vec<String> = Vec::new();
        let relative_cwd = cwd
            .strip_prefix(&self.root)
            .context("the current directory is outside the workspace")?;
        let joined = relative_cwd.join(typed);
        for component in joined.components() {
            match component {
                Component::Normal(part) => parts.push(
                    part.to_str()
                        .with_context(|| format!("{typed:?} is not valid UTF-8"))?
                        .to_owned(),
                ),
                Component::CurDir => {}
                Component::ParentDir => {
                    if parts.pop().is_none() {
                        bail!("{typed} is outside the workspace");
                    }
                }
                Component::RootDir | Component::Prefix(_) => {
                    bail!("{typed}: give a path relative to the workspace");
                }
            }
        }
        let path = parts.join("/");
        if !path.is_empty() {
            self.check_repo_path(&path)?;
        }
        Ok(path)
    }

    /// Refuses paths the server would refuse, and ones that would land in `.shunya/` on a
    /// case-insensitive file system.
    pub fn check_repo_path(&self, path: &str) -> anyhow::Result<()> {
        check_path(path).map_err(|reason| anyhow::anyhow!("invalid path {path:?}: {reason}"))?;
        if self.state.case_insensitive && path.split('/').any(|s| s.eq_ignore_ascii_case(DIR)) {
            bail!("invalid path {path:?}: it would be inside {DIR} on this file system");
        }
        Ok(())
    }

    /// Where a repository path lives on disk. `path` must be valid.
    pub fn disk_path(&self, path: &str) -> PathBuf {
        let mut disk = self.root.clone();
        disk.extend(path.split('/'));
        disk
    }

    /// The local state of a tracked file, without following symlinks.
    pub fn local(&self, path: &str) -> anyhow::Result<Local> {
        let disk = self.disk_path(path);
        // Never look through a symlinked directory: it could point outside.
        if self.has_symlinked_parent(path)? {
            return Ok(Local::Other);
        }
        match fs::symlink_metadata(&disk) {
            Ok(meta) if meta.is_file() => Ok(Local::File(hash_file(&disk)?)),
            Ok(_) => Ok(Local::Other),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Local::Absent),
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => Ok(Local::Absent),
            Err(error) => Err(error.into()),
        }
    }

    fn has_symlinked_parent(&self, path: &str) -> anyhow::Result<bool> {
        let mut dir = self.root.clone();
        let segments: Vec<&str> = path.split('/').collect();
        for segment in &segments[..segments.len() - 1] {
            dir.push(segment);
            match fs::symlink_metadata(&dir) {
                Ok(meta) if meta.file_type().is_symlink() => return Ok(true),
                Ok(_) => {}
                Err(_) => return Ok(false),
            }
        }
        Ok(false)
    }

    /// Every regular file at or below a tracked path, as repository paths, plus names
    /// that are not valid repository paths. Symlinks are not followed.
    pub fn walk(&self, tracked: &str) -> anyhow::Result<(Vec<String>, Vec<String>)> {
        let mut files = Vec::new();
        let mut invalid = Vec::new();
        if !tracked.is_empty() && self.has_symlinked_parent(tracked)? {
            return Ok((files, invalid));
        }
        let start = if tracked.is_empty() {
            self.root.clone()
        } else {
            self.disk_path(tracked)
        };
        let meta = match fs::symlink_metadata(&start) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((files, invalid)),
            Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
                return Ok((files, invalid));
            }
            Err(error) => return Err(error.into()),
        };
        if meta.is_file() {
            files.push(tracked.to_owned());
            return Ok((files, invalid));
        }
        if !meta.is_dir() {
            return Ok((files, invalid));
        }
        let mut stack = vec![(start, tracked.to_owned())];
        while let Some((dir, prefix)) = stack.pop() {
            for entry in
                fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))?
            {
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    invalid.push(format!("{prefix}/{}", name.to_string_lossy()));
                    continue;
                };
                if prefix.is_empty() && name == DIR {
                    continue;
                }
                let path = if prefix.is_empty() {
                    name.to_owned()
                } else {
                    format!("{prefix}/{name}")
                };
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    stack.push((entry.path(), path));
                } else if kind.is_file() {
                    // Saved upstream copies are never committed, unless the repository
                    // itself has a file by that name.
                    if is_theirs_copy(&path) && !self.state.files.contains_key(&path) {
                        continue;
                    }
                    if self.check_repo_path(&path).is_ok() {
                        files.push(path);
                    } else {
                        invalid.push(path);
                    }
                }
                // Symlinks and special files are not versioned.
            }
        }
        files.sort();
        invalid.sort();
        Ok((files, invalid))
    }

    /// Writes a downloaded file into `.shunya/tmp`, ready for [`Workspace::install`].
    pub fn stage(&self, bytes: &[u8]) -> anyhow::Result<tempfile::TempPath> {
        let mut temp = tempfile::Builder::new()
            .prefix("staged-")
            .tempfile_in(self.root.join(DIR).join(TMP))?;
        temp.write_all(bytes)?;
        temp.as_file().sync_all()?;
        Ok(temp.into_temp_path())
    }

    /// Moves a staged file to a repository path, creating directories as needed. Refuses
    /// to go through a symlink or a file, so it never writes outside the workspace.
    pub fn install(&self, staged: tempfile::TempPath, path: &str) -> anyhow::Result<()> {
        self.check_repo_path(path)?;
        let target = self.prepare_parent(path)?;
        if let Ok(meta) = fs::symlink_metadata(&target)
            && meta.is_dir()
        {
            bail!("cannot write {path}: a directory is in the way");
        }
        staged
            .persist(&target)
            .with_context(|| format!("cannot write {path}"))?;
        Ok(())
    }

    fn prepare_parent(&self, path: &str) -> anyhow::Result<PathBuf> {
        let mut dir = self.root.clone();
        let segments: Vec<&str> = path.split('/').collect();
        for segment in &segments[..segments.len() - 1] {
            dir.push(segment);
            match fs::symlink_metadata(&dir) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                Ok(_) => bail!("cannot write {path}: {} is not a directory", dir.display()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&dir)
                        .with_context(|| format!("cannot create {}", dir.display()))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(dir.join(segments[segments.len() - 1]))
    }

    /// Deletes a tracked file, then any directories it leaves empty, up to `keep`.
    pub fn remove(&self, path: &str, keep: &str) -> anyhow::Result<()> {
        let disk = self.disk_path(path);
        match fs::remove_file(&disk) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("cannot delete {path}")),
        }
        let mut current = path;
        while let Some(cut) = current.rfind('/') {
            current = &current[..cut];
            if current.len() <= keep.len() {
                break;
            }
            if fs::remove_dir(self.disk_path(current)).is_err() {
                break;
            }
        }
        Ok(())
    }

    /// The outermost ancestor of `path` that exists on disk as something other than a
    /// directory (a file or symlink), which would stop `path` from being written.
    pub fn blocking_ancestor(&self, path: &str) -> Option<String> {
        let segments: Vec<&str> = path.split('/').collect();
        let mut dir = self.root.clone();
        for (i, segment) in segments[..segments.len() - 1].iter().enumerate() {
            dir.push(segment);
            match fs::symlink_metadata(&dir) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Some(segments[..=i].join("/")),
                Err(_) => return None,
            }
        }
        None
    }

    /// Whether `path` is a real directory holding nothing but regular files listed in
    /// `going` (and directories that hold the same), so that deleting those files removes
    /// it entirely.
    pub fn is_dir_of(&self, path: &str, going: &BTreeSet<String>) -> bool {
        fn check(dir: &Path, prefix: &str, going: &BTreeSet<String>) -> bool {
            let Ok(entries) = fs::read_dir(dir) else {
                return false;
            };
            let mut any = false;
            for entry in entries {
                let Ok(entry) = entry else { return false };
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    return false;
                };
                let path = format!("{prefix}/{name}");
                let Ok(kind) = entry.file_type() else {
                    return false;
                };
                let ok = if kind.is_dir() {
                    check(&entry.path(), &path, going)
                } else {
                    kind.is_file() && going.contains(&path)
                };
                if !ok {
                    return false;
                }
                any = true;
            }
            any
        }
        if self.has_symlinked_parent(path).unwrap_or(true) {
            return false;
        }
        let disk = self.disk_path(path);
        match fs::symlink_metadata(&disk) {
            Ok(meta) if meta.is_dir() => check(&disk, path, going),
            _ => false,
        }
    }

    /// Deletes a saved upstream copy, then the directories it leaves empty that were made
    /// only to hold it. Never deletes a directory.
    pub fn remove_theirs(&self, theirs: &str) -> anyhow::Result<()> {
        if !is_theirs_copy(theirs) {
            bail!("{theirs} is not a saved upstream copy");
        }
        let disk = self.disk_path(theirs);
        match fs::symlink_metadata(&disk) {
            Ok(meta) if meta.is_file() => {
                fs::remove_file(&disk).with_context(|| format!("cannot delete {theirs}"))?;
            }
            Ok(_) => return Ok(()),
            Err(_) => return Ok(()),
        }
        let mut current = theirs;
        while let Some(cut) = current.rfind('/') {
            current = &current[..cut];
            if !is_theirs_copy(current) || fs::remove_dir(self.disk_path(current)).is_err() {
                break;
            }
        }
        Ok(())
    }

    /// Fails if two paths would be one file on this file system.
    pub fn check_case(&self, paths: impl IntoIterator<Item = String>) -> anyhow::Result<()> {
        if !self.state.case_insensitive {
            return Ok(());
        }
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for path in paths {
            let mut names = vec![path.as_str()];
            names.extend(shunya_api::ancestors(&path));
            for name in names {
                let folded = name.to_lowercase();
                match seen.get(&folded) {
                    Some(other) if other != name => {
                        bail!(
                            "{other} and {name} differ only in case, which this file system cannot hold"
                        )
                    }
                    Some(_) => {}
                    None => {
                        seen.insert(folded, name.to_owned());
                    }
                }
            }
        }
        Ok(())
    }
}

/// Reads a file and its hash, refusing files too large for the server.
pub fn read_file(path: &Path) -> anyhow::Result<(Vec<u8>, String)> {
    let mut bytes = Vec::new();
    File::open(path)
        .with_context(|| format!("cannot open {}", path.display()))?
        .take(MAX_BLOB_SIZE as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BLOB_SIZE {
        bail!("{} is larger than 16 MiB", path.display());
    }
    let hash = hex::encode(Sha256::digest(&bytes));
    Ok((bytes, hash))
}

fn hash_file(path: &Path) -> anyhow::Result<String> {
    let mut hasher = Sha256::new();
    let mut file = File::open(path)?;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn probe_case_insensitive(dir: &Path) -> anyhow::Result<bool> {
    let probe = dir.join("case-probe");
    File::create(&probe)?;
    let insensitive = dir.join("CASE-PROBE").exists();
    fs::remove_file(&probe)?;
    Ok(insensitive)
}

fn read_json<T: DeserializeOwned>(path: &Path) -> anyhow::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => {
            Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
                format!("{} is corrupt", path.display())
            })?))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", path.display())),
    }
}

/// Replaces a file so that a reader sees the old or the new contents, never a mix.
fn write_atomically(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().expect("a metadata file has a parent");
    let mut temp = tempfile::Builder::new()
        .prefix(".write-")
        .tempfile_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path)
        .with_context(|| format!("cannot write {}", path.display()))?;
    sync_dir(dir)
}

fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}
