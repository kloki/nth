//! Saved sessions: one JSON file per session, listed newest first. Sessions
//! are not tied to the directory they ran in; the list is ordered by time.

use std::{
    collections::HashMap,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use base64::Engine;
use fs2::FileExt;
use nth_context::Paths;
use nth_directories::Directories;
use nth_protocol::{Image, MAX_IMAGE_BYTES, Message};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{Ledger, Session, compaction};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("neither XDG_DATA_HOME nor HOME is set, so nth has nowhere to save")]
    NoDataDir,
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("{}: {source}", path.display())]
    Json {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("a blocking task failed: {0}")]
    Task(#[from] tokio::task::JoinError),
    #[error("saved Curios root {} {reason}", root.display())]
    CurioRoot { root: PathBuf, reason: &'static str },
    #[error("refusing Curios deletion through symlink {}", path.display())]
    CurioSymlink { path: PathBuf },
    #[error(transparent)]
    Title(#[from] crate::title::Error),
    #[error("timed out waiting for session lock {}; another nth process may be saving it; try again", .0.display())]
    LockTimeout(PathBuf),
    #[error("{}: saved session is not a JSON object", .0.display())]
    InvalidSession(PathBuf),
}

const LOCK_WAIT: Duration = Duration::from_secs(3);
const LOCK_POLL: Duration = Duration::from_millis(10);

/// Dropping a save future tells a blocking worker not to start a write.
struct SaveGuard(Arc<AtomicBool>);

impl Drop for SaveGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// What the resume picker shows of a saved session.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub id: Uuid,
    /// The chosen name, or the first line of the first prompt.
    pub title: String,
    /// Whether the title was chosen manually.
    pub renamed: bool,
    pub cwd: PathBuf,
    /// Where it started, when it moved into a worktree.
    pub origin: Option<PathBuf>,
    /// The main checkout it belongs to, whichever worktree it runs in, or
    /// its directory outside a repository.
    pub state_root: PathBuf,
    pub model: String,
    pub updated_at: SystemTime,
}

/// How long ago `then` was, in its largest whole unit, as the resume
/// picker and `nth session list` say it: `now`, `5m`, `3h`, `2d`.
pub fn age(now: SystemTime, then: SystemTime) -> String {
    let secs = now.duration_since(then).unwrap_or(Duration::ZERO).as_secs();
    match secs {
        0..60 => "now".into(),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// The fewest hex digits a query needs to be read as the start of an id:
/// the first group of a hyphenated one. Fewer would catch words and
/// numbers typed to find a title.
pub const ID_PREFIX: usize = 8;

/// The hex digits of the id, or the start of one, that `query` is: a whole
/// id, or `ID_PREFIX` hex digits or more (hyphens ignored).
pub(crate) fn id_digits(query: &str) -> Option<String> {
    let query = query.trim();
    if let Ok(id) = Uuid::try_parse(query) {
        return Some(id.simple().to_string());
    }
    if !query.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
        return None;
    }
    let digits: String = query
        .chars()
        .filter(char::is_ascii_hexdigit)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    (digits.len() >= ID_PREFIX).then_some(digits)
}

/// The sessions `query` names by id, as indices into `sessions` in their
/// order: the one whose whole id it is, or else those whose id starts with
/// it. Empty when it is no id nor the start of one.
pub fn named_by_id(sessions: &[Summary], query: &str) -> Vec<usize> {
    let Some(digits) = id_digits(query) else {
        return Vec::new();
    };
    (0..sessions.len())
        .filter(|&i| sessions[i].id.simple().to_string().starts_with(&digits))
        .collect()
}

/// What [`Store::delete_session`] removed besides the save, and what it
/// could not.
#[derive(Debug, Default)]
pub struct Deleted {
    pub removed: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, io::Error)>,
}

impl Deleted {
    /// Notes one removal; one that was never there is neither.
    fn record(&mut self, path: PathBuf, result: io::Result<()>) {
        match result {
            Ok(()) => self.removed.push(path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => self.failed.push((path, e)),
        }
    }
}

/// What [`list`] reads of a save: the fields the picker shows, which skips
/// the history. The title is saved beside the session so the list never
/// parses one; saves from before it carry none and are parsed whole.
#[derive(Deserialize)]
struct Head {
    id: Uuid,
    cwd: PathBuf,
    #[serde(default)]
    origin: Option<PathBuf>,
    #[serde(default)]
    state_root: Option<PathBuf>,
    model: String,
    updated_at: SystemTime,
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// Where nth keeps what it saves: `$XDG_DATA_HOME/nth`, or
/// `~/.local/share/nth` when that is unset.
pub fn data_dir() -> Result<PathBuf, Error> {
    Paths::from_env().nth_data().ok_or(Error::NoDataDir)
}

#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The store under `$XDG_DATA_HOME/nth/sessions`, or
    /// `~/.local/share/nth/sessions` when that is unset.
    pub fn open() -> Result<Self, Error> {
        Ok(Self::at(data_dir()?.join("sessions")))
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    /// Writes `session`, replacing its earlier save. An unnamed session
    /// nothing was asked in yet is skipped.
    pub async fn save(&self, session: &Session) -> Result<(), Error> {
        if session.is_empty() && session.name.is_none() {
            return Ok(());
        }
        let store = self.clone();
        let session = session.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let guard = SaveGuard(cancelled.clone());
        let result = tokio::task::spawn_blocking(move || {
            let _lock = store.lock_until(session.id, LOCK_WAIT, Some(&cancelled))?;
            if cancelled.load(Ordering::SeqCst) {
                return Ok(());
            }
            store.save_locked(&session)
        })
        .await?;
        drop(guard);
        result
    }

    /// The lock lives in a separate, permanent file: replacing the JSON or
    /// deleting a session must never change the inode other writers lock.
    fn lock(&self, id: Uuid) -> Result<std::fs::File, Error> {
        self.lock_until(id, LOCK_WAIT, None)
    }

    fn lock_until(
        &self,
        id: Uuid,
        wait: Duration,
        cancelled: Option<&AtomicBool>,
    ) -> Result<std::fs::File, Error> {
        std::fs::create_dir_all(&self.dir).map_err(io_at(&self.dir))?;
        let path = self.dir.join(format!("{id}.lock"));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(io_at(&path))?;
        let deadline = Instant::now() + wait;
        loop {
            if cancelled.is_some_and(|flag| flag.load(Ordering::SeqCst)) {
                return Err(io_at(&path)(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "session save cancelled",
                )));
            }
            match file.try_lock_exclusive() {
                Ok(()) => return Ok(file),
                Err(e) if e.kind() == fs2::lock_contended_error().kind() => {
                    if Instant::now() >= deadline {
                        return Err(Error::LockTimeout(path));
                    }
                    std::thread::sleep(
                        LOCK_POLL.min(deadline.saturating_duration_since(Instant::now())),
                    );
                }
                Err(e) => return Err(io_at(&path)(e)),
            }
        }
    }

    /// Caller holds the session's lock until the rename and directory sync.
    fn save_locked(&self, session: &Session) -> Result<(), Error> {
        let json_error = |source| Error::Json {
            path: self.path(session.id),
            source,
        };
        let mut json = serde_json::to_value(session).map_err(json_error)?;
        // The title goes beside the session for [`Head`]; loading ignores it.
        if let Some(fields) = json.as_object_mut() {
            fields.insert("title".into(), session.title().into());
        }
        let json = serde_json::to_vec_pretty(&json).map_err(json_error)?;
        self.write_locked(session.id, &json)
    }

    fn write_locked(&self, id: Uuid, json: &[u8]) -> Result<(), Error> {
        // Written aside and renamed over, so a crash mid-write never leaves
        // a half file in place of the last good save. The temporary name is
        // unique even if an earlier process died before removing its file.
        static SAVES: AtomicU64 = AtomicU64::new(0);
        let n = SAVES.fetch_add(1, Ordering::Relaxed);
        let path = self.path(id);
        let tmp = self
            .dir
            .join(format!("{}.{}.{n}.json.tmp", id, std::process::id()));
        let written = write_synced(&tmp, json, &path);
        if written.is_err() {
            // A full disk or a folder gone mid-write leaves no stray half.
            // One cut short by quitting or a crash stays until the session
            // is deleted.
            let _ = std::fs::remove_file(&tmp);
        }
        written?;
        std::fs::File::open(&self.dir)
            .map_err(io_at(&self.dir))?
            .sync_all()
            .map_err(io_at(&self.dir))?;
        Ok(())
    }

    /// Rename a saved session. A later save of an open copy wins over this.
    pub async fn rename(&self, id: Uuid, text: &str) -> Result<String, Error> {
        let name = crate::title::validate(text)?;
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = store.lock(id)?;
            let path = store.path(id);
            let json = std::fs::read(&path).map_err(io_at(&path))?;
            let mut value: serde_json::Value =
                serde_json::from_slice(&json).map_err(|source| Error::Json {
                    path: path.clone(),
                    source,
                })?;
            let fields = value
                .as_object_mut()
                .ok_or_else(|| Error::InvalidSession(path.clone()))?;
            fields.insert("name".into(), name.clone().into());
            fields.insert("title".into(), name.clone().into());
            let json =
                serde_json::to_vec_pretty(&value).map_err(|source| Error::Json { path, source })?;
            store.write_locked(id, &json)?;
            Ok(name)
        })
        .await?
    }

    /// Every saved session, the most recently used first. Files that don't
    /// parse, from a newer nth say, are left out rather than failing the list.
    pub async fn list(&self) -> Result<Vec<Summary>, Error> {
        let dir = self.dir.clone();
        // Parsing every session is CPU work, too much for the runtime.
        tokio::task::spawn_blocking(move || list(&dir)).await?
    }

    /// What every saved session spent, newest first; the histories are
    /// skipped.
    pub async fn spending(&self) -> Result<Vec<Spending>, Error> {
        let dir = self.dir.clone();
        tokio::task::spawn_blocking(move || spending(&dir)).await?
    }

    pub async fn load(&self, id: Uuid) -> Result<Session, Error> {
        let path = self.path(id);
        let json = tokio::fs::read(&path).await.map_err(io_at(&path))?;
        let mut session: Session =
            serde_json::from_slice(&json).map_err(|source| Error::Json { path, source })?;
        if session.state_root.is_none() {
            session.state_root = Some(session.state_root());
        }
        load_images(&mut session.messages, &self.images()).await;
        Ok(session)
    }

    /// The folder every session's image files live under, one folder per
    /// session; a subagent's go in its parent's.
    pub fn images(&self) -> PathBuf {
        self.dir.join("images")
    }

    /// Removes `id`'s save; one that was never saved is an error.
    pub async fn delete(&self, id: Uuid) -> Result<(), Error> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || {
            let _lock = store.lock(id)?;
            store.delete_locked(id)
        })
        .await?
    }

    fn delete_locked(&self, id: Uuid) -> Result<(), Error> {
        let path = self.path(id);
        std::fs::remove_file(&path).map_err(io_at(&path))?;
        // A save cut short, on quitting or by a crash, leaves its temp file,
        // and no later save replaces one named its own, so they stay until
        // here. The save is gone either way, so a temp file that stays is
        // no reason to fail.
        let prefix = format!("{id}.");
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with(&prefix) && name.ends_with(".json.tmp") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    /// Removes `session`'s save, then whatever else it kept, each only if it
    /// is there: its plan, its work folder, its monitor logs, its images and
    /// its Curios workspace. Its worktrees stay, since they may hold work
    /// not merged yet.
    ///
    /// A Curios folder it refuses to follow fails the call before anything
    /// is removed, so the session can still be deleted once that is fixed.
    /// Once the save is gone nothing finds the session again, so a folder
    /// that will not go is reported in [`Deleted::failed`] and the rest are
    /// removed all the same.
    pub async fn delete_session(&self, session: &Session) -> Result<Deleted, Error> {
        let (saved, origin, cwd, cached, id) = (
            session.state_root.clone(),
            session.origin.clone(),
            session.cwd.clone(),
            session.curio_root.clone(),
            session.id,
        );
        // Finding the main checkout asks git and the Curios check walks the
        // folder's ancestors, so off the runtime; the root is worked out once
        // so every folder is found under the same one.
        let (root, curios) = tokio::task::spawn_blocking(move || {
            let root = crate::session::state_root(saved.as_deref(), origin.as_deref(), &cwd);
            let curios = curio_owner_dir(&root, cached.as_deref(), &id.to_string())?;
            Ok::<_, Error>((root, curios))
        })
        .await??;
        self.delete(id).await?;
        let mut deleted = Deleted::default();
        let plan = crate::plan::plan_path(&root, &id);
        deleted.record(plan.clone(), tokio::fs::remove_file(&plan).await);
        let dirs = [
            nth_work::work_dir(&root, &id.to_string()),
            self.monitor_dir(id),
            // Its subagents' images too: they keep theirs in its folder.
            self.images_dir(id),
        ];
        for dir in dirs.into_iter().chain(curios) {
            let result = tokio::fs::remove_dir_all(&dir).await;
            deleted.record(dir, result);
        }
        Ok(deleted)
    }

    /// The session used last, if any was saved.
    pub async fn latest(&self) -> Result<Option<Session>, Error> {
        match self.list().await?.first() {
            Some(summary) => self.load(summary.id).await.map(Some),
            None => Ok(None),
        }
    }

    /// Where the read tool keeps the images `id` and its subagents showed
    /// the model: beside the saves, so a store in a test keeps its own, and
    /// under `images`, the only folder a load reads them back from.
    pub fn images_dir(&self, id: Uuid) -> PathBuf {
        self.images().join(id.to_string())
    }

    /// Where the monitors `id` starts log, one file each: beside its images,
    /// so deleting the session finds them and a store in a test keeps its own.
    pub fn monitor_dir(&self, id: Uuid) -> PathBuf {
        self.dir.join("monitors").join(id.to_string())
    }

    fn path(&self, id: Uuid) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }
}

/// Session `id`'s Curios folder in the main checkout of `state_root`, where
/// the tools made it; the `cached` root when git cannot say, because that
/// is no longer a repository or git itself is missing, so the save can go
/// all the same. Never follows a replaced ancestor into another directory.
fn curio_owner_dir(
    state_root: &Path,
    cached: Option<&Path>,
    id: &str,
) -> Result<Option<PathBuf>, Error> {
    let root = match nth_curios::owner_root(state_root) {
        Ok(root) => root,
        Err(_) => match cached {
            Some(root) => root.to_path_buf(),
            None => return Ok(None),
        },
    };
    let refused = |reason| Error::CurioRoot {
        root: root.clone(),
        reason,
    };
    if !root.is_absolute() {
        return Err(refused("is not absolute"));
    }
    if root
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(refused("contains a parent traversal"));
    }
    // The root and what Curios made below it; its ancestors are the
    // system's (macOS keeps temporary folders under `/var`, a symlink).
    let dirs = Directories::from_root(&root);
    let dir = dirs.curio_owner(id);
    for current in [root.clone(), dirs.nth(), dirs.curios(), dir.clone()] {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Error::CurioSymlink { path: current });
            }
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_at(&current)(e)),
        }
    }
    Ok(Some(dir))
}

/// Writes `bytes` to `tmp`, syncs it and renames it over `path`.
fn write_synced(tmp: &Path, bytes: &[u8], path: &Path) -> Result<(), Error> {
    let mut file = std::fs::File::create(tmp).map_err(io_at(tmp))?;
    file.write_all(bytes).map_err(io_at(tmp))?;
    file.sync_all().map_err(io_at(tmp))?;
    std::fs::rename(tmp, path).map_err(io_at(path))
}

/// Reads the bytes of every image the tools showed, which the save leaves
/// out, once, so the requests of a resumed session need not. Only images a
/// request still carries are read, those after the last compaction, and an
/// image shown twice is held once. An image whose file is gone, or is not
/// one the store wrote, stays without them, and its requests carry a note
/// in its place.
async fn load_images(messages: &mut [Message], root: &Path) {
    // No folder, no images to read.
    let Ok(root) = tokio::fs::canonicalize(root).await else {
        return;
    };
    let start = compaction::last_marker(messages).map_or(0, |at| at + 1);
    let mut read: HashMap<String, Arc<str>> = HashMap::new();
    for message in &mut messages[start..] {
        let Message::ToolResult { images, .. } = message else {
            continue;
        };
        for image in images {
            if let Some(data) = read.get(&image.sha256) {
                image.data = Some(data.clone());
            } else if let Some(bytes) = image_bytes(image, &root).await {
                let data: Arc<str> = base64::engine::general_purpose::STANDARD
                    .encode(bytes)
                    .into();
                read.insert(image.sha256.clone(), data.clone());
                image.data = Some(data);
            }
        }
    }
}

/// The bytes of `image`'s file, when it is one the store wrote: a plain
/// file under `root` (the session JSON names the path, and anything that
/// edits it must not get another file sent to a provider), within the cap,
/// and the bytes the image's hash names.
async fn image_bytes(image: &Image, root: &Path) -> Option<Vec<u8>> {
    let meta = tokio::fs::symlink_metadata(&image.path).await.ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE_BYTES as u64 {
        return None;
    }
    let path = tokio::fs::canonicalize(&image.path).await.ok()?;
    if !path.starts_with(root) {
        return None;
    }
    let bytes = tokio::fs::read(&path).await.ok()?;
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    (sha256 == image.sha256 && bytes.len() <= MAX_IMAGE_BYTES).then_some(bytes)
}

/// What `parse` reads out of every saved session in `dir`; one it cannot
/// read is left out.
pub(crate) fn scan<T>(dir: &Path, parse: impl Fn(&[u8]) -> Option<T>) -> Result<Vec<T>, Error> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        // Nothing saved yet.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_at(dir)(e)),
    };
    Ok(entries
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| std::fs::read(&path).ok())
        .filter_map(|json| parse(&json))
        .collect())
}

fn list(dir: &Path) -> Result<Vec<Summary>, Error> {
    let mut sessions = scan(dir, summary)?;
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
    Ok(sessions)
}

/// What a saved session spent, without its history.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Spending {
    pub id: Uuid,
    pub updated_at: SystemTime,
    #[serde(default)]
    pub usage: Ledger,
}

fn spending(dir: &Path) -> Result<Vec<Spending>, Error> {
    let mut sessions: Vec<Spending> = scan(dir, |json| serde_json::from_slice(json).ok())?;
    sessions.sort_by_key(|s| std::cmp::Reverse(s.updated_at));
    Ok(sessions)
}

pub(crate) fn summary(json: &[u8]) -> Option<Summary> {
    let head: Head = serde_json::from_slice(json).ok()?;
    let renamed = head.name.is_some();
    let title = match head.name.or(head.title) {
        Some(title) => title,
        // Saved before the title was kept beside the session.
        None => serde_json::from_slice::<Session>(json)
            .ok()?
            .title()
            .unwrap_or_default(),
    };
    let state_root = crate::session::state_root(
        head.state_root.as_deref(),
        head.origin.as_deref(),
        &head.cwd,
    );
    Some(Summary {
        id: head.id,
        title,
        renamed,
        cwd: head.cwd,
        origin: head.origin,
        state_root,
        model: head.model,
        updated_at: head.updated_at,
    })
}

fn io_at(path: &Path) -> impl FnOnce(io::Error) -> Error {
    let path = path.to_path_buf();
    move |source| Error::Io { path, source }
}

#[cfg(test)]
mod tests {
    use nth_protocol::Message;

    use super::*;

    fn session(prompt: &str, at_secs: u64) -> Session {
        let mut session = Session::new("glm-5.3", "/repo".into());
        session.messages.push(Message::User(prompt.into()));
        session.updated_at = SystemTime::UNIX_EPOCH + Duration::from_secs(at_secs);
        session
    }

    /// An image of `bytes` at `path`, written there, as the store's
    /// session would show it.
    fn shown(path: PathBuf, bytes: &[u8]) -> Image {
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("creates");
        std::fs::write(&path, bytes).expect("writes");
        Image {
            mime: "image/png".into(),
            sha256: format!("{:x}", Sha256::digest(bytes)),
            width: 1,
            height: 1,
            path,
            data: None,
        }
    }

    fn result(images: Vec<Image>) -> Message {
        Message::ToolResult {
            call_id: "1".into(),
            content: "Image read".into(),
            images,
            is_error: false,
        }
    }

    /// The images of the tool results in `session` once saved and loaded.
    async fn loaded(store: &Store, session: &Session) -> Vec<Image> {
        store.save(session).await.expect("saves");
        let loaded = store.load(session.id).await.expect("loads");
        loaded
            .messages
            .into_iter()
            .flat_map(|m| match m {
                Message::ToolResult { images, .. } => images,
                _ => Vec::new(),
            })
            .collect()
    }

    fn data(images: &[Image]) -> Vec<Option<&str>> {
        images.iter().map(|i| i.data.as_deref()).collect()
    }

    #[tokio::test]
    async fn loading_reads_the_images_the_save_left_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let folder = store.images().join("parent");
        let kept = shown(folder.join("kept.png"), b"png");
        let gone = shown(folder.join("gone.png"), b"gif");
        std::fs::remove_file(&gone.path).expect("removes");
        let mut session = session("look", 1);
        session.messages.push(result(vec![kept, gone]));

        let images = loaded(&store, &session).await;
        assert_eq!(
            data(&images),
            [Some("cG5n"), None],
            "the gone file's stays empty"
        );
    }

    #[tokio::test]
    async fn only_the_stores_own_image_files_are_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let folder = store.images().join("parent");
        let outside = shown(dir.path().join("secret.png"), b"key");
        let mut wrong_hash = shown(folder.join("edited.png"), b"png");
        wrong_hash.sha256 = format!("{:x}", Sha256::digest(b"other"));
        let mut link = shown(dir.path().join("target.png"), b"key");
        let link_path = folder.join("link.png");
        std::os::unix::fs::symlink(&link.path, &link_path).expect("links");
        link.path = link_path;
        let escape = Image {
            path: folder.join("../../../secret.png"),
            ..outside.clone()
        };
        let mut session = session("look", 1);
        session
            .messages
            .push(result(vec![outside, wrong_hash, link, escape]));

        let images = loaded(&store, &session).await;
        assert_eq!(data(&images), [None, None, None, None]);
    }

    #[tokio::test]
    async fn an_image_shown_twice_is_held_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let image = shown(store.images().join("parent/a.png"), b"png");
        let mut session = session("look", 1);
        session.messages.push(result(vec![image.clone()]));
        session.messages.push(result(vec![image]));

        let images = loaded(&store, &session).await;
        let (Some(first), Some(second)) = (&images[0].data, &images[1].data) else {
            panic!("both read: {images:?}");
        };
        assert!(Arc::ptr_eq(first, second));
    }

    #[tokio::test]
    async fn images_before_the_last_compaction_are_not_read() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let folder = store.images().join("parent");
        let mut session = session("look", 1);
        session
            .messages
            .push(result(vec![shown(folder.join("old.png"), b"old")]));
        session.messages.push(Message::Compaction {
            summary: "looked".into(),
            recent: String::new(),
            background: String::new(),
        });
        session
            .messages
            .push(result(vec![shown(folder.join("new.png"), b"new")]));

        let images = loaded(&store, &session).await;
        assert_eq!(data(&images), [None, Some("bmV3")]);
    }

    #[tokio::test]
    async fn reads_what_every_session_spent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let mut spent = session("fix the build", 2);
        let turn = spent.usage.open(crate::Spend::new("glm-5.3", None));
        spent.usage.spend_mut(turn).count(nth_protocol::Usage {
            input: 10,
            ..Default::default()
        });
        store.save(&spent).await.expect("saves");
        store.save(&session("older", 1)).await.expect("saves");

        let spending = store.spending().await.expect("reads");
        assert_eq!(spending.len(), 2);
        assert_eq!(spending[0].id, spent.id, "newest first");
        assert_eq!(spending[0].usage, spent.usage);
        assert!(spending[1].usage.spends().is_empty());
    }

    #[tokio::test]
    async fn lists_saved_sessions_newest_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let old = session("fix the build\nplease", 1);
        let new = session("add resume", 2);
        store.save(&old).await.expect("saves");
        store.save(&new).await.expect("saves");

        let titles: Vec<_> = store
            .list()
            .await
            .expect("lists")
            .into_iter()
            .map(|s| s.title)
            .collect();

        assert_eq!(titles, ["add resume", "fix the build"]);
        assert_eq!(store.latest().await.expect("loads"), Some(new));
        assert_eq!(store.load(old.id).await.expect("loads"), old);
    }

    #[tokio::test]
    async fn lists_the_main_checkout_of_every_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let main = dir.path().join("main");
        // Beside the main checkout, so only its gitfile leads back there.
        let linked = dir.path().join("linked");
        let gitdir = main.join(".git/worktrees/linked");
        std::fs::create_dir_all(&gitdir).expect("creates");
        std::fs::create_dir_all(&linked).expect("creates");
        std::fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .expect("writes");
        let started_in = |cwd: &Path, at_secs| {
            let mut started = Session::new("glm-5.3", cwd.into());
            started.messages.push(Message::User("fix it".into()));
            started.updated_at = SystemTime::UNIX_EPOCH + Duration::from_secs(at_secs);
            started
        };
        let in_linked = started_in(&linked, 4);
        let mut unrecorded = started_in(&linked, 3);
        unrecorded.state_root = None;
        let mut moved = started_in(&dir.path().join("gone"), 2);
        moved.origin = Some(main.clone());
        moved.state_root = None;
        let plain = dir.path().join("plain");
        let outside = started_in(&plain, 1);
        for session in [&in_linked, &unrecorded, &moved, &outside] {
            store.save(session).await.expect("saves");
        }
        let roots = async || -> Vec<PathBuf> {
            let listed = store.list().await.expect("lists");
            listed.into_iter().map(|s| s.state_root).collect()
        };

        assert_eq!(
            roots().await,
            [main.clone(), main.clone(), main.clone(), plain]
        );

        std::fs::remove_dir_all(&linked).expect("removes");
        assert_eq!(roots().await[0], main, "recorded, so it outlives it");
    }

    #[tokio::test]
    async fn saving_again_replaces_the_session_and_its_listing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let mut saved = session("first prompt", 1);
        store.save(&saved).await.expect("first save");

        saved.messages[0] = Message::User("revised prompt".into());
        saved.messages.push(Message::User("another message".into()));
        saved.model = "new-model".into();
        saved.updated_at = SystemTime::UNIX_EPOCH + Duration::from_secs(2);
        store.save(&saved).await.expect("second save");

        assert_eq!(store.load(saved.id).await.expect("loads"), saved);
        let listed = store.list().await.expect("lists");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, saved.id);
        assert_eq!(listed[0].title, "revised prompt");
        assert_eq!(listed[0].model, "new-model");
        assert_eq!(listed[0].updated_at, saved.updated_at);
    }

    #[tokio::test]
    async fn overlapping_saves_each_write_their_own_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let first = session("first", 1);
        let mut second = first.clone();
        second.messages.push(Message::User("second".into()));

        // Through two stores on one folder, which a count per store would
        // not keep apart.
        let other = Store::at(dir.path());
        let (a, b) = tokio::join!(store.save(&first), other.save(&second));
        a.expect("first saves");
        b.expect("second saves");

        let loaded = store.load(first.id).await.expect("parses");
        assert!(loaded == first || loaded == second, "one whole save");
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .expect("reads")
            .map(|entry| entry.expect("entry").file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[tokio::test]
    async fn rename_waits_for_save_then_reads_its_new_history() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let mut session = session("first", 1);
        store.save(&session).await.unwrap();
        let lock = store.lock(session.id).unwrap();
        let other = Store::at(dir.path());
        let id = session.id;
        let rename = tokio::spawn(async move { other.rename(id, "chosen").await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!rename.is_finished(), "rename must wait for the writer");

        session.messages.push(Message::User("new history".into()));
        store.save_locked(&session).unwrap();
        drop(lock);
        rename.await.unwrap().unwrap();

        let loaded = store.load(id).await.unwrap();
        assert_eq!(loaded.messages, session.messages);
        assert_eq!(loaded.name.as_deref(), Some("chosen"));
    }

    #[tokio::test]
    async fn cancelled_waiting_save_cannot_overwrite_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let session = session("first", 1);
        store.save(&session).await.unwrap();
        let lock = store.lock(session.id).unwrap();
        let other = store.clone();
        let saved = session.clone();
        let task = tokio::spawn(async move { other.save(&saved).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        drop(lock);
        store.rename(session.id, "recovered").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            store.load(session.id).await.unwrap().name.as_deref(),
            Some("recovered")
        );
    }

    #[test]
    fn lock_wait_is_bounded_and_explains_the_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let id = Uuid::new_v4();
        let _lock = store.lock(id).unwrap();
        let start = Instant::now();
        let error = store
            .lock_until(id, Duration::from_millis(30), None)
            .unwrap_err();
        assert!(matches!(error, Error::LockTimeout(_)));
        assert!(error.to_string().contains("try again"));
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn rename_preserves_unknown_nested_fields_and_message_variants() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let session = session("first", 1);
        store.save(&session).await.unwrap();
        let path = store.path(session.id);
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        value["future"] = serde_json::json!({"nested": [{"unknown": [1, true, null]}]});
        value["messages"][0] = serde_json::json!({"future_message": {"data": [1, 2]}});
        std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        store.rename(session.id, "chosen").await.unwrap();
        let actual: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        value["name"] = "chosen".into();
        value["title"] = "chosen".into();
        assert_eq!(actual, value);
        let listed = store.list().await.unwrap();
        assert_eq!(listed[0].title, "chosen");
    }

    // A separate test process models another running nth holding the lock.
    #[test]
    fn cross_process_writer() {
        let Some(dir) = std::env::var_os("NTH_TEST_LOCK_DIR") else {
            return;
        };
        let dir = PathBuf::from(dir);
        let id: Uuid = std::env::var("NTH_TEST_LOCK_ID").unwrap().parse().unwrap();
        let store = Store::at(&dir);
        let _lock = store.lock(id).unwrap();
        std::fs::write(dir.join("ready"), "").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !dir.join("release").exists() {
            assert!(std::time::Instant::now() < deadline, "parent timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
        let json = std::fs::read(store.path(id)).unwrap();
        let mut session: Session = serde_json::from_slice(&json).unwrap();
        session
            .messages
            .push(Message::User("from another process".into()));
        store.save_locked(&session).unwrap();
    }

    #[tokio::test]
    async fn rename_waits_for_a_writer_in_another_process() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let session = session("first", 1);
        store.save(&session).await.unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "store::tests::cross_process_writer"])
            .env("NTH_TEST_LOCK_DIR", dir.path())
            .env("NTH_TEST_LOCK_ID", session.id.to_string())
            .spawn()
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !dir.path().join("ready").exists() {
            assert!(tokio::time::Instant::now() < deadline, "child timed out");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let other = store.clone();
        let id = session.id;
        let rename = tokio::spawn(async move { other.rename(id, "chosen").await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!rename.is_finished(), "another process holds the lock");
        std::fs::write(dir.path().join("release"), "").unwrap();
        rename.await.unwrap().unwrap();
        assert!(child.wait().unwrap().success());
        let loaded = store.load(id).await.unwrap();
        assert_eq!(loaded.name.as_deref(), Some("chosen"));
        assert_eq!(
            loaded.messages.last(),
            Some(&Message::User("from another process".into()))
        );
    }

    #[tokio::test]
    async fn named_empty_session_saves_lists_and_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let mut session = Session::new("glm", dir.path().into());
        session.name = Some("fresh".into());
        assert!(session.is_empty());

        store.save(&session).await.unwrap();
        let listed = store.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, session.id);
        assert_eq!(listed[0].title, "fresh");
        assert!(listed[0].renamed);
        let resumed = store.latest().await.unwrap().unwrap();
        assert_eq!(resumed, session);
        assert!(resumed.is_empty());
    }

    #[tokio::test]
    async fn deletes_a_saved_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let kept = session("keep", 1);
        let gone = session("drop", 2);
        store.save(&kept).await.expect("saves");
        store.save(&gone).await.expect("saves");

        // What saves cut short left, and one of the kept session's.
        let left = |id: Uuid, n: u32| dir.path().join(format!("{id}.1.{n}.json.tmp"));
        std::fs::write(left(gone.id, 1), "{").expect("writes");
        std::fs::write(left(gone.id, 2), "").expect("writes");
        std::fs::write(left(kept.id, 3), "{").expect("writes");

        store.delete(gone.id).await.expect("deletes");

        let listed = store.list().await.expect("lists");
        assert_eq!(listed.iter().map(|s| s.id).collect::<Vec<_>>(), [kept.id]);
        assert!(!left(gone.id, 1).exists() && !left(gone.id, 2).exists());
        assert!(left(kept.id, 3).exists(), "another session's stays");
        assert!(matches!(
            store.delete(gone.id).await,
            Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound
        ));
    }

    #[tokio::test]
    async fn a_save_from_before_titles_still_lists_by_its_prompt() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        let old = session("fix the build", 1);
        let json = serde_json::to_vec(&old).expect("serializes");
        assert!(!json.windows(7).any(|w| w == b"\"title\""));
        std::fs::write(dir.path().join(format!("{}.json", old.id)), json).expect("writes");

        let listed = store.list().await.expect("lists");

        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].title, "fix the build");
        assert_eq!(listed[0].id, old.id);
        assert!(!listed[0].renamed);
    }

    #[tokio::test]
    async fn rename_persists_and_later_saves_win() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let session = session("original", 1);
        store.save(&session).await.unwrap();
        assert_eq!(
            store.rename(session.id, "  chosen  ").await.unwrap(),
            "chosen"
        );
        let listed = store.list().await.unwrap();
        assert_eq!(listed[0].title, "chosen");
        assert!(listed[0].renamed);
        assert_eq!(
            store.load(session.id).await.unwrap().name.as_deref(),
            Some("chosen")
        );
        assert!(store.rename(session.id, "bad\nname").await.is_err());
        assert_eq!(store.list().await.unwrap()[0].title, "chosen");
        store.save(&session).await.unwrap();
        let listed = store.list().await.unwrap();
        assert_eq!(listed[0].title, "original");
        assert!(!listed[0].renamed);
    }

    #[test]
    fn summary_uses_name_without_parsing_history() {
        let session = session("original", 1);
        let mut value = serde_json::to_value(session).unwrap();
        value["name"] = "chosen".into();
        value["title"] = "stale".into();
        value["messages"] = "not a valid history".into();
        let listed = summary(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(listed.title, "chosen");
        assert!(listed.renamed);
    }

    #[tokio::test]
    async fn skips_empty_sessions_and_unreadable_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());
        store
            .save(&Session::new("glm-5.3", "/repo".into()))
            .await
            .expect("saves");
        std::fs::write(dir.path().join("broken.json"), "{").expect("writes");

        assert_eq!(store.list().await.expect("lists"), []);
        assert_eq!(store.latest().await.expect("loads"), None);
    }

    #[tokio::test]
    async fn a_broken_curios_store_never_stops_a_save_or_load() {
        let repo = tempfile::tempdir().expect("tempdir");
        let status = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(repo.path())
            .status()
            .expect("runs git");
        assert!(status.success());
        let mut session = Session::new("glm-5.3", repo.path().into());
        session.messages.push(Message::User("hi".into()));
        session.curio_root = Some(repo.path().canonicalize().expect("exists"));
        session.curio_receipts.insert("batch".into());
        // An ignore exception that would put the session's state in git,
        // which the Curios store refuses to open with.
        let curios = repo.path().join(".nth/curios");
        std::fs::create_dir_all(&curios).expect("creates");
        std::fs::write(
            curios.join(".gitignore"),
            format!("*\n!{0}/\n!{0}/state.json\n", session.id),
        )
        .expect("writes");
        assert!(session.acknowledge_curios().await.is_err());
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path());

        store.save(&session).await.expect("saves");
        let loaded = store.load(session.id).await.expect("loads");

        assert_eq!(loaded.curio_receipts, session.curio_receipts);
    }

    #[tokio::test]
    async fn a_missing_directory_is_an_empty_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("nope"));

        assert_eq!(store.list().await.expect("lists"), []);
    }

    #[test]
    fn ages_round_down_to_the_largest_unit() {
        let now = SystemTime::now();
        let ago = |secs| age(now, now - Duration::from_secs(secs));

        assert_eq!(ago(5), "now");
        assert_eq!(ago(5 * 60 + 59), "5m");
        assert_eq!(ago(3 * 3_600), "3h");
        assert_eq!(ago(2 * 86_400 + 1), "2d");
    }

    /// A session that ran in `cwd`, with a prompt so it saves.
    fn prompted(cwd: PathBuf) -> Session {
        let mut session = Session::new("glm", cwd);
        session.messages.push(Message::User("fix it".into()));
        session
    }

    fn touch(file: &Path) {
        std::fs::create_dir_all(file.parent().expect("a folder")).expect("creates");
        std::fs::write(file, "x").expect("writes");
    }

    #[tokio::test]
    async fn delete_session_removes_every_folder_it_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let repo = dir.path().join("repo");
        let mut session = prompted(repo.clone());
        // Moved into a worktree: everything it kept is still under the
        // main checkout, and the worktree is left for its unmerged work.
        let worktree = repo.join(".nth/worktrees/x");
        session.set_cwd(worktree.clone(), Some(repo.clone()));
        // Not a repository, so the cached root is where its Curios are.
        session.curio_root = Some(repo.clone());
        store.save(&session).await.expect("saves");
        let other = prompted(repo.clone());
        let plan = session.plan_path();
        let work = session.work_dir();
        let monitors = store.monitor_dir(session.id);
        let images = store.images_dir(session.id);
        let curios = repo.join(".nth/curios").join(session.id.to_string());
        let kept = [
            other.plan_path(),
            worktree.join("main.rs"),
            repo.join(".nth/curios/another-session/source/index.html"),
        ];
        for file in [
            &plan,
            &work.join("01-a/item.md"),
            &monitors.join("1.log"),
            &images.join("ab.png"),
            &curios.join("source/index.html"),
        ]
        .into_iter()
        .chain(&kept)
        {
            touch(file);
        }

        let deleted = store.delete_session(&session).await.expect("deletes");

        let all = [plan, work, monitors, images, curios];
        assert_eq!(deleted.removed, all);
        assert!(deleted.failed.is_empty(), "{:?}", deleted.failed);
        assert!(all.iter().all(|path| !path.exists()), "{all:?}");
        assert!(store.list().await.expect("lists").is_empty());
        assert!(kept.iter().all(|path| path.exists()), "{kept:?}");
        assert!(store.delete_session(&session).await.is_err(), "gone");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_session_removes_the_rest_past_a_folder_that_will_not_go() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let session = prompted(dir.path().join("repo"));
        store.save(&session).await.expect("saves");
        let plan = session.plan_path();
        let monitors = store.monitor_dir(session.id);
        let images = store.images_dir(session.id);
        for file in [&plan, &monitors.join("1.log"), &images.join("ab.png")] {
            touch(file);
        }
        // Its parent read-only, the monitor folder cannot be unlinked.
        let parent = monitors.parent().expect("a folder").to_path_buf();
        let mode = |bits| std::fs::Permissions::from_mode(bits);
        std::fs::set_permissions(&parent, mode(0o555)).expect("chmods");
        // Root writes through any mode, so there is nothing to refuse.
        let refuses = std::fs::write(parent.join("probe"), "x").is_err();

        let deleted = store.delete_session(&session).await;

        std::fs::set_permissions(&parent, mode(0o755)).expect("chmods back");
        let deleted = deleted.expect("deletes the save");
        if refuses {
            assert_eq!(deleted.removed, [plan.clone(), images.clone()]);
            let failed: Vec<&PathBuf> = deleted.failed.iter().map(|(path, _)| path).collect();
            assert_eq!(failed, [&monitors]);
            assert!(monitors.exists());
        }
        assert!(!plan.exists() && !images.exists());
        assert!(store.list().await.expect("lists").is_empty());
    }

    #[tokio::test]
    async fn delete_session_without_a_plan_or_work_removes_only_the_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let session = prompted(dir.path().join("repo"));
        store.save(&session).await.expect("saves");

        let deleted = store.delete_session(&session).await.expect("deletes");

        assert!(deleted.removed.is_empty(), "{:?}", deleted.removed);
        assert!(deleted.failed.is_empty(), "{:?}", deleted.failed);
        assert!(store.list().await.expect("lists").is_empty());
    }

    #[tokio::test]
    async fn delete_session_finds_curios_in_the_state_root_not_a_stale_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).expect("creates");
        let init = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .arg(&repo)
            .status()
            .expect("runs git");
        assert!(init.success());
        let stale = dir.path().join("stale");
        let mut session = prompted(repo.clone());
        session.curio_root = Some(stale.clone());
        store.save(&session).await.expect("saves");
        let id = session.id.to_string();
        let own = repo
            .canonicalize()
            .expect("exists")
            .join(".nth/curios")
            .join(&id);
        let cached = stale.join(".nth/curios").join(&id);
        std::fs::create_dir_all(&own).expect("creates");
        std::fs::create_dir_all(&cached).expect("creates");

        let deleted = store.delete_session(&session).await.expect("deletes");

        assert_eq!(deleted.removed.as_slice(), std::slice::from_ref(&own));
        assert!(!own.exists());
        assert!(cached.exists(), "a stale cached root is left alone");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_session_refuses_a_curio_folder_through_a_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        // A linked `.nth` below the root, and a root that is itself a link.
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).expect("creates");
        std::os::unix::fs::symlink(target.path(), repo.join(".nth")).expect("links");
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(target.path(), &linked).expect("links");
        for (root, behind) in [
            (repo, target.path().join("curios")),
            (linked, target.path().join(".nth/curios")),
        ] {
            let mut session = prompted(root.clone());
            session.curio_root = Some(root);
            store.save(&session).await.expect("saves");
            let followed = behind.join(session.id.to_string());
            std::fs::create_dir_all(&followed).expect("creates");

            let refused = store.delete_session(&session).await;

            assert!(
                matches!(refused, Err(Error::CurioSymlink { .. })),
                "{refused:?}"
            );
            assert!(followed.exists(), "nothing behind the link is removed");
            store.delete(session.id).await.expect("the save was kept");
        }
    }

    #[tokio::test]
    async fn delete_session_refuses_a_relative_or_traversing_curio_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).expect("creates");
        for root in ["repo".into(), repo.join("../elsewhere")] {
            let mut session = prompted(dir.path().join("gone"));
            session.curio_root = Some(root);
            store.save(&session).await.expect("saves");
            // Without the guard, the traversing root would reach this.
            let reached = dir
                .path()
                .join("elsewhere/.nth/curios")
                .join(session.id.to_string());
            std::fs::create_dir_all(&reached).expect("creates");

            let refused = store.delete_session(&session).await;

            assert!(
                matches!(refused, Err(Error::CurioRoot { .. })),
                "{refused:?}"
            );
            assert!(reached.exists());
            store.delete(session.id).await.expect("the save was kept");
        }
    }

    #[tokio::test]
    async fn delete_session_with_its_repository_gone_still_removes_the_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::at(dir.path().join("sessions"));
        let mut session = prompted(dir.path().join("gone"));
        session.curio_root = Some(session.cwd.clone());
        store.save(&session).await.expect("saves");

        let deleted = store.delete_session(&session).await.expect("deletes");

        assert!(deleted.removed.is_empty(), "{:?}", deleted.removed);
        assert!(store.list().await.expect("lists").is_empty());
    }
}
