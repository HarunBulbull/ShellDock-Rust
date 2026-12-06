use super::{
    authenticate, blocking, context, err, is_transport_error, ssh_error, Backend, Context,
    FileEntry, Result,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ssh2::{Session, Sftp};
use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};
use tauri::{ipc::Channel, State};

fn linked(metadata: &fs::Metadata) -> bool {
    // Windows cloud placeholders are also reparse points, but are not links.
    // Rust's file type distinguishes name-surrogate links/junctions from them.
    metadata.file_type().is_symlink()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDirectory {
    path: String,
    parent: Option<String>,
    entries: Vec<FileEntry>,
}
fn local_path(path: &Path) -> String {
    let value = path.to_string_lossy();
    if let Some(rest) = value.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{rest}")
    } else {
        value.strip_prefix("\\\\?\\").unwrap_or(&value).into()
    }
}
fn browse(path: &Path) -> Result<LocalDirectory> {
    let path = fs::canonicalize(path).map_err(err)?;
    let mut entries = Vec::new();
    for entry in fs::read_dir(&path).map_err(err)? {
        let entry = entry.map_err(err)?;
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        entries.push(FileEntry {
            name: entry.file_name().to_string_lossy().into(),
            path: local_path(&entry.path()),
            size: metadata.len(),
            directory: metadata.is_dir(),
            symlink: linked(&metadata),
            modified: metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|t| t.as_secs())
                .unwrap_or(0),
            permissions: None,
        });
    }
    entries.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(LocalDirectory {
        parent: path.parent().map(local_path),
        path: local_path(&path),
        entries,
    })
}
#[tauri::command]
pub async fn list_local(path: Option<String>) -> Result<LocalDirectory> {
    blocking(move || {
        let folder = path
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))
            .or_else(|| std::env::var_os("HOME").map(PathBuf::from))
            .ok_or("Choose a local folder.")?;
        browse(&folder)
    })
    .await
}

fn available_local_destination(directory: &Path, item_name: &str) -> PathBuf {
    let initial = directory.join(item_name);
    if fs::symlink_metadata(&initial).is_err() {
        return initial;
    }
    let path = Path::new(item_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(item_name);
    let ext = path.extension().and_then(|e| e.to_str());
    let mut index = 2usize;
    loop {
        let candidate_name = match ext {
            Some(ext) if !ext.is_empty() => format!("{stem} copy {index}.{ext}"),
            _ => format!("{stem} copy {index}"),
        };
        let candidate = directory.join(candidate_name);
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        index += 1;
    }
}

fn copy_local_recursive(source: &Path, destination: &Path, depth: usize) -> Result<()> {
    if depth > 128 {
        return Err("Folder copy exceeds maximum nesting depth.".into());
    }
    let metadata = fs::symlink_metadata(source).map_err(err)?;
    if linked(&metadata) {
        return Ok(());
    }
    if metadata.is_dir() {
        fs::create_dir_all(destination).map_err(err)?;
        for entry in fs::read_dir(source).map_err(err)? {
            let entry = entry.map_err(err)?;
            let name = entry.file_name();
            copy_local_recursive(&entry.path(), &destination.join(name), depth + 1)?;
        }
    } else if metadata.is_file() {
        fs::copy(source, destination).map_err(err)?;
    }
    Ok(())
}

fn local_operation(action: &str, paths: &[String], name: Option<&str>) -> Result<()> {
    if paths.is_empty() {
        return Err("Select an item.".into());
    }
    if action == "rename" && paths.len() != 1 {
        return Err("Select one item to rename.".into());
    }
    if action == "mkdir" {
        let parent = Path::new(&paths[0]);
        if !parent.is_dir() {
            return Err("Target local directory does not exist.".into());
        }
        let folder_name = name.ok_or("Folder name required.")?;
        download_name(folder_name)?;
        let target = parent.join(folder_name);
        if fs::symlink_metadata(&target).is_ok() {
            return Err("An item with this name already exists.".into());
        }
        fs::create_dir(&target).map_err(err)?;
        return Ok(());
    }
    if action == "copy" {
        let target_dir = Path::new(name.ok_or("Destination folder required.")?);
        if !target_dir.is_dir() {
            return Err("Destination local folder does not exist.".into());
        }
        for value in paths {
            let source = Path::new(value);
            if source.parent() == Some(target_dir) {
                continue;
            }
            let item_name = source
                .file_name()
                .and_then(|v| v.to_str())
                .ok_or("Cannot copy a filesystem root.")?;
            download_name(item_name)?;
            let destination = available_local_destination(target_dir, item_name);
            copy_local_recursive(source, &destination, 0)?;
        }
        return Ok(());
    }
    for value in paths {
        let path = Path::new(value);
        if !path.is_absolute() || path.parent().is_none() || path.file_name().is_none() {
            return Err("A filesystem root cannot be changed.".into());
        }
        let metadata = fs::symlink_metadata(path).map_err(err)?;
        match action {
            "rename" => {
                let name = name.ok_or("Name required.")?;
                download_name(name)?;
                let destination = path.with_file_name(name);
                if destination == path {
                    continue;
                }
                if fs::symlink_metadata(&destination).is_ok() {
                    return Err("An item with this name already exists.".into());
                }
                fs::rename(path, destination).map_err(err)?;
            }
            "delete" => {
                // remove_dir_all does not traverse directory symlinks/junctions.
                if metadata.is_dir() {
                    fs::remove_dir_all(path).map_err(err)?;
                } else {
                    fs::remove_file(path).map_err(err)?;
                }
            }
            _ => return Err("Unsupported local operation.".into()),
        }
    }
    Ok(())
}
#[tauri::command]
pub async fn local_action(action: String, paths: Vec<String>, name: Option<String>) -> Result<()> {
    blocking(move || local_operation(&action, &paths, name.as_deref())).await
}

fn default_true() -> bool {
    true
}

/// Read/write chunk for SFTP streams. libssh2 keeps up to 4× the read buffer
/// in flight and pipelines the whole write buffer, so large chunks are what
/// make transfers fast on high-latency links.
const CHUNK: usize = 1024 * 1024;
/// Backoff between reconnect attempts after a transport failure (seconds).
const RETRY_DELAYS: [u64; 9] = [1, 2, 4, 8, 15, 30, 30, 60, 60];
const MAX_WORKERS: usize = 8;
const MAX_REPORTED_ERRORS: usize = 20;

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchRequest {
    pub job_id: String,
    pub sources: Vec<String>,
    pub destination: String,
    pub upload: bool,
    /// `skip` keeps existing files, `replace` overwrites them, `different`
    /// overwrites only when the size differs (used to resume a batch).
    pub policy: String,
    /// Re-read uploaded files from the server and compare every byte.
    #[serde(default = "default_true")]
    pub verify: bool,
    /// Parallel SFTP connections used for files (1–8).
    #[serde(default)]
    pub workers: Option<u32>,
}
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchProgress {
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub completed_files: u64,
    pub total_files: u64,
    pub skipped_files: u64,
    pub failed_files: u64,
    pub current: String,
    pub status: String,
    pub bytes_per_sec: u64,
    /// Transient state such as "Connection lost — reconnecting (2/7)…".
    pub message: Option<String>,
    /// What every completed file was checked against: `size` or `content`.
    pub verification: String,
    pub errors: Vec<String>,
}
struct Item {
    local: PathBuf,
    remote: String,
    directory: bool,
    size: u64,
    mtime: Option<u64>,
}

/// Why a step failed, which decides what happens next.
enum Fail {
    Cancelled,
    /// The connection broke: reconnect and resume.
    Transport(String),
    /// Only this file failed (permissions, verification, …): record and continue.
    Item(String),
    /// The whole batch cannot continue (authentication, disk full, …).
    Fatal(String),
}

fn check(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err("Transfer cancelled.".into())
    } else {
        Ok(())
    }
}
fn check_fail(cancel: &AtomicBool) -> std::result::Result<(), Fail> {
    if cancel.load(Ordering::Relaxed) {
        Err(Fail::Cancelled)
    } else {
        Ok(())
    }
}
fn ssh_fail(e: ssh2::Error) -> Fail {
    if is_transport_error(&e) {
        Fail::Transport(ssh_error(&e))
    } else {
        Fail::Item(e.to_string())
    }
}
/// `ssh2::File` I/O errors lose the libssh2 error code. A cheap round trip
/// tells whether the connection itself is still healthy.
fn remote_io_fail(sftp: &Sftp, e: std::io::Error) -> Fail {
    if e.kind() == std::io::ErrorKind::TimedOut || sftp.realpath(Path::new(".")).is_err() {
        Fail::Transport(format!("The connection to the server was lost ({e})."))
    } else {
        Fail::Item(e.to_string())
    }
}
fn local_fail(path: &Path, e: std::io::Error) -> Fail {
    if e.kind() == std::io::ErrorKind::StorageFull {
        Fail::Fatal(format!("The local disk is full ({}).", path.display()))
    } else {
        Fail::Item(format!("{}: {e}", path.display()))
    }
}
fn connect_fail(message: String) -> Fail {
    if message.starts_with("Authentication failed") || message.starts_with("Host key") {
        Fail::Fatal(message)
    } else {
        Fail::Transport(message)
    }
}
fn sleep_cancellable(seconds: u64, cancel: &AtomicBool) -> std::result::Result<(), Fail> {
    let until = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < until {
        check_fail(cancel)?;
        thread::sleep(Duration::from_millis(100));
    }
    check_fail(cancel)
}

fn remote_join(base: &str, name: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), name)
}
pub fn staging_path(destination: &str, extension: &str) -> String {
    let parent = destination
        .rsplit_once('/')
        .map(|(parent, _)| parent)
        .unwrap_or(".");
    remote_join(
        parent,
        &format!(".shelldock-{}.{extension}", uuid::Uuid::new_v4()),
    )
}
pub fn remote_item_name(path: &str) -> Result<&str> {
    let value = path
        .rsplit('/')
        .find(|s| !s.is_empty())
        .ok_or("Cannot transfer a filesystem root.")?;
    validate_name(value)?;
    Ok(value)
}
fn validate_name(value: &str) -> Result<()> {
    if value.is_empty() || matches!(value, "." | "..") || value.contains(['/', '\\', '\0']) {
        return Err("Unsafe transfer filename.".into());
    }
    Ok(())
}
pub fn download_name(value: &str) -> Result<()> {
    validate_name(value)?;
    #[cfg(windows)]
    {
        let stem = value.split('.').next().unwrap_or("").to_ascii_uppercase();
        if value.contains([':', '*', '?', '"', '<', '>', '|'])
            || value.ends_with([' ', '.'])
            || ["CON", "PRN", "AUX", "NUL"].contains(&stem.as_str())
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.ends_with(['1', '2', '3', '4', '5', '6', '7', '8', '9']))
        {
            return Err(format!("Filename cannot be saved on Windows: {value}"));
        }
    }
    Ok(())
}
pub fn remote_stat(sftp: &Sftp, path: &str) -> Result<Option<ssh2::FileStat>> {
    remote_stat_fail(sftp, path).map_err(|f| match f {
        Fail::Transport(m) | Fail::Item(m) | Fail::Fatal(m) => m,
        Fail::Cancelled => "Transfer cancelled.".into(),
    })
}
fn remote_stat_fail(sftp: &Sftp, path: &str) -> std::result::Result<Option<ssh2::FileStat>, Fail> {
    match sftp.lstat(Path::new(path)) {
        Ok(s) => Ok(Some(s)),
        Err(e) if matches!(e.code(), ssh2::ErrorCode::SFTP(2 | 10)) => Ok(None),
        Err(e) => Err(ssh_fail(e)),
    }
}

/// Shared, thread-safe progress for one batch. Workers add bytes lock-free;
/// reports are throttled except for state changes and file starts.
struct Shared<'a> {
    progress: Mutex<BatchProgress>,
    bytes: AtomicU64,
    report: &'a (dyn Fn(&BatchProgress) + Sync),
    last_report: Mutex<Instant>,
    rate: Mutex<(Instant, u64, u64)>,
    cancel: &'a AtomicBool,
    fatal: Mutex<Option<String>>,
    reconnecting: AtomicUsize,
}
impl<'a> Shared<'a> {
    fn new(
        progress: BatchProgress,
        report: &'a (dyn Fn(&BatchProgress) + Sync),
        cancel: &'a AtomicBool,
    ) -> Self {
        let bytes = AtomicU64::new(progress.completed_bytes);
        Self {
            progress: Mutex::new(progress),
            bytes,
            report,
            last_report: Mutex::new(Instant::now() - Duration::from_secs(1)),
            rate: Mutex::new((Instant::now(), 0, 0)),
            cancel,
            fatal: Mutex::new(None),
            reconnecting: AtomicUsize::new(0),
        }
    }
    fn snapshot(&self) -> BatchProgress {
        let mut p = self.progress.lock().unwrap().clone();
        p.completed_bytes = self.bytes.load(Ordering::Relaxed);
        let now = Instant::now();
        let mut rate = self.rate.lock().unwrap();
        let elapsed = now.duration_since(rate.0).as_secs_f64();
        if elapsed >= 0.75 {
            let delta = p.completed_bytes.saturating_sub(rate.1) as f64;
            let instant = (delta / elapsed) as u64;
            rate.2 = if rate.2 == 0 {
                instant
            } else {
                (rate.2 as f64 * 0.5 + instant as f64 * 0.5) as u64
            };
            rate.0 = now;
            rate.1 = p.completed_bytes;
        }
        p.bytes_per_sec = rate.2;
        p
    }
    fn emit(&self, force: bool) {
        {
            let mut last = self.last_report.lock().unwrap();
            if !force && last.elapsed() < Duration::from_millis(150) {
                return;
            }
            *last = Instant::now();
        }
        let snapshot = self.snapshot();
        (self.report)(&snapshot);
    }
    fn update(&self, force: bool, change: impl FnOnce(&mut BatchProgress)) {
        change(&mut self.progress.lock().unwrap());
        self.emit(force);
    }
    fn add_bytes(&self, n: u64) {
        self.bytes.fetch_add(n, Ordering::Relaxed);
        self.emit(false);
    }
    fn remove_bytes(&self, n: u64) {
        let mut current = self.bytes.load(Ordering::Relaxed);
        loop {
            match self.bytes.compare_exchange_weak(
                current,
                current.saturating_sub(n),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }
    fn adjust_total(&self, planned: u64, actual: u64) {
        if planned != actual {
            let mut p = self.progress.lock().unwrap();
            p.total_bytes = p.total_bytes.saturating_sub(planned) + actual;
        }
    }
    fn record_failure(&self, what: &str, message: &str) {
        self.update(true, |p| {
            p.failed_files += 1;
            if p.errors.len() < MAX_REPORTED_ERRORS {
                p.errors.push(format!("{what}: {message}"));
            }
        });
    }
    fn set_fatal(&self, message: String) {
        let mut fatal = self.fatal.lock().unwrap();
        if fatal.is_none() {
            *fatal = Some(message);
        }
    }
    fn aborted(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.fatal.lock().unwrap().is_some()
    }
    fn begin_reconnect(&self, attempt: usize, reason: &str) {
        self.reconnecting.fetch_add(1, Ordering::Relaxed);
        self.update(true, |p| {
            p.status = "reconnecting".into();
            p.message = Some(format!(
                "Connection lost — reconnecting (attempt {} of {})… {reason}",
                attempt + 1,
                RETRY_DELAYS.len()
            ));
        });
    }
    fn end_reconnect(&self) {
        if self.reconnecting.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.update(true, |p| {
                if p.status == "reconnecting" {
                    p.status = "transferring".into();
                }
                p.message = None;
            });
        }
    }
}

/// One SFTP connection owned by a worker; reconnects lazily.
struct Conn<'a> {
    ctx: &'a Context,
    link: Option<(Session, Sftp)>,
}
impl<'a> Conn<'a> {
    fn new(ctx: &'a Context) -> Self {
        Self { ctx, link: None }
    }
    fn sftp(&mut self) -> std::result::Result<&Sftp, Fail> {
        if self.link.is_none() {
            let session = authenticate(self.ctx).map_err(connect_fail)?;
            // Transfers may wait on slow disks (rename, close); give each
            // blocking call more room than interactive operations.
            session.set_timeout(self.ctx.options.session_timeout_ms().max(60_000));
            let sftp = session.sftp().map_err(ssh_fail)?;
            self.link = Some((session, sftp));
        }
        Ok(&self.link.as_ref().unwrap().1)
    }
    fn reset(&mut self) {
        self.link = None;
    }
}

/// Runs `op` until it succeeds, reconnecting after transport failures with
/// backoff. `op` keeps its own resume state between attempts; the attempt
/// counter restarts whenever `progress()` shows forward movement.
fn retrying<T>(
    shared: &Shared<'_>,
    conn: &mut Conn<'_>,
    progress: &dyn Fn() -> u64,
    mut op: impl FnMut(&mut Conn<'_>) -> std::result::Result<T, Fail>,
) -> std::result::Result<T, Fail> {
    let mut attempt = 0usize;
    let mut mark = progress();
    loop {
        if let Err(e) = check_fail(shared.cancel) {
            break Err(e);
        }
        match op(conn) {
            Err(Fail::Transport(reason)) => {
                conn.reset();
                if progress() > mark {
                    attempt = 0;
                    mark = progress();
                }
                if attempt >= RETRY_DELAYS.len() {
                    break Err(Fail::Fatal(format!(
                        "The connection could not be restored after {} attempts: {reason}",
                        RETRY_DELAYS.len()
                    )));
                }
                shared.begin_reconnect(attempt, &reason);
                let slept = sleep_cancellable(RETRY_DELAYS[attempt], shared.cancel);
                shared.end_reconnect();
                if let Err(e) = slept {
                    break Err(e);
                }
                attempt += 1;
            }
            other => break other,
        }
    }
}

struct PlanContext<'a> {
    items: &'a mut Vec<Item>,
    state: &'a mut BatchProgress,
    cancel: &'a AtomicBool,
    last_report: Instant,
    report: &'a (dyn Fn(&BatchProgress) + Sync),
}

impl PlanContext<'_> {
    fn tick(&mut self, current: &str) {
        if self.last_report.elapsed().as_millis() >= 100 {
            self.state.current = current.to_string();
            (self.report)(self.state);
            self.last_report = Instant::now();
        }
    }
    fn skip_invalid(&mut self, what: String, message: String) {
        self.state.failed_files += 1;
        self.state.total_files += 1;
        if self.state.errors.len() < MAX_REPORTED_ERRORS {
            self.state.errors.push(format!("{what}: {message}"));
        }
    }
}

fn plan_upload(
    local: &Path,
    remote: String,
    plan: &mut PlanContext<'_>,
    depth: usize,
) -> std::result::Result<(), Fail> {
    check_fail(plan.cancel)?;
    if depth > 128 || plan.items.len() > 2_000_000 {
        return Err(Fail::Fatal(
            "Transfer tree exceeds the planning limit.".into(),
        ));
    }
    let metadata = fs::symlink_metadata(local).map_err(|e| local_fail(local, e))?;
    if linked(&metadata) || (!metadata.is_dir() && !metadata.is_file()) {
        plan.state.skipped_files += 1;
        plan.state.total_files += 1;
        return Ok(());
    }
    let directory = metadata.is_dir();
    let size = if directory { 0 } else { metadata.len() };
    plan.items.push(Item {
        local: local.into(),
        remote: remote.clone(),
        directory,
        size,
        mtime: metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs()),
    });
    if !directory {
        plan.state.total_files += 1;
        plan.state.total_bytes += size;
    }
    plan.tick(&local.to_string_lossy());
    if directory {
        let mut children = fs::read_dir(local)
            .map_err(|e| local_fail(local, e))?
            .collect::<std::io::Result<Vec<_>>>()
            .map_err(|e| local_fail(local, e))?;
        children.sort_by_key(|e| e.file_name());
        for entry in children {
            let filename = entry.file_name();
            let Some(filename) = filename.to_str() else {
                plan.skip_invalid(
                    entry.path().to_string_lossy().into_owned(),
                    "Filename is not valid UTF-8.".into(),
                );
                continue;
            };
            if let Err(e) = validate_name(filename) {
                plan.skip_invalid(entry.path().to_string_lossy().into_owned(), e);
                continue;
            }
            plan_upload(
                &entry.path(),
                remote_join(&remote, filename),
                plan,
                depth + 1,
            )?;
        }
    }
    Ok(())
}
fn plan_download(
    sftp: &Sftp,
    remote: &str,
    local: PathBuf,
    stat_hint: Option<&ssh2::FileStat>,
    plan: &mut PlanContext<'_>,
    depth: usize,
) -> std::result::Result<(), Fail> {
    check_fail(plan.cancel)?;
    if depth > 128 || plan.items.len() > 2_000_000 {
        return Err(Fail::Fatal(
            "Transfer tree exceeds the planning limit.".into(),
        ));
    }
    let fetched_stat;
    let stat = match stat_hint.filter(|s| s.perm.is_some()) {
        Some(s) => s,
        None => {
            fetched_stat = sftp
                .lstat(Path::new(remote))
                .map_err(|e| match ssh_fail(e) {
                    Fail::Item(m) => Fail::Fatal(format!("{remote}: {m}")),
                    other => other,
                })?;
            &fetched_stat
        }
    };
    if stat.file_type() == ssh2::FileType::Symlink || (!stat.is_dir() && !stat.is_file()) {
        plan.state.skipped_files += 1;
        plan.state.total_files += 1;
        return Ok(());
    }
    let directory = stat.is_dir();
    let size = if directory { 0 } else { stat.size.unwrap_or(0) };
    plan.items.push(Item {
        local: local.clone(),
        remote: remote.into(),
        directory,
        size,
        mtime: stat.mtime,
    });
    if !directory {
        plan.state.total_files += 1;
        plan.state.total_bytes += size;
    }
    plan.tick(remote);
    if directory {
        let mut children = sftp.readdir(Path::new(remote)).map_err(ssh_fail)?;
        children.sort_by(|a, b| a.0.cmp(&b.0));
        for (path, child_stat) in children {
            let Some(filename) = path.file_name().and_then(|v| v.to_str()) else {
                plan.skip_invalid(
                    path.to_string_lossy().into_owned(),
                    "Filename is not valid UTF-8.".into(),
                );
                continue;
            };
            if matches!(filename, "." | "..") {
                continue;
            }
            let child_remote = remote_join(remote, filename);
            if let Err(e) = download_name(filename) {
                plan.skip_invalid(child_remote, e);
                continue;
            }
            plan_download(
                sftp,
                &child_remote,
                local.join(filename),
                Some(&child_stat),
                plan,
                depth + 1,
            )?;
        }
    }
    Ok(())
}

pub fn commit_remote(
    sftp: &Sftp,
    temp: &str,
    destination: &str,
    replace_existing: bool,
) -> Result<()> {
    if !replace_existing {
        return sftp
            .rename(
                Path::new(temp),
                Path::new(destination),
                Some(ssh2::RenameFlags::empty()),
            )
            .map_err(err);
    }
    // SFTP v3 does not provide portable overwrite flags. Preserve the old file
    // until the staged file is installed, and restore it if the second rename fails.
    let backup = staging_path(destination, "backup");
    sftp.rename(
        Path::new(destination),
        Path::new(&backup),
        Some(ssh2::RenameFlags::empty()),
    )
    .map_err(err)?;
    if let Err(error) = sftp.rename(
        Path::new(temp),
        Path::new(destination),
        Some(ssh2::RenameFlags::empty()),
    ) {
        return match sftp.rename(
            Path::new(&backup),
            Path::new(destination),
            Some(ssh2::RenameFlags::empty()),
        ) {
            Ok(()) => Err(format!("Replacement failed; original restored: {error}")),
            Err(_) => Err(format!(
                "Replacement failed. Original is preserved at {backup}: {error}"
            )),
        };
    }
    sftp.unlink(Path::new(&backup)).map_err(|error| {
        format!("File replaced, but the original backup could not be removed: {backup}: {error}")
    })
}

/// Compares the uploaded file byte-for-byte with the local source.
fn verify_upload(
    sftp: &Sftp,
    item: &Item,
    cancel: &AtomicBool,
    left: &mut [u8],
    right: &mut [u8],
) -> std::result::Result<(), Fail> {
    let mut local = fs::File::open(&item.local).map_err(|e| local_fail(&item.local, e))?;
    let mut remote = sftp.open(Path::new(&item.remote)).map_err(ssh_fail)?;
    let mut total = 0u64;
    loop {
        check_fail(cancel)?;
        let n = local
            .read(&mut left[..])
            .map_err(|e| local_fail(&item.local, e))?;
        if n == 0 {
            break;
        }
        let mut filled = 0;
        while filled < n {
            let got = remote
                .read(&mut right[filled..n])
                .map_err(|e| remote_io_fail(sftp, e))?;
            if got == 0 {
                return Err(Fail::Item(format!(
                    "Upload verification failed: file size changed at {}",
                    item.remote
                )));
            }
            filled += got;
        }
        if left[..n] != right[..n] {
            return Err(Fail::Item(format!(
                "Upload verification failed: server contents differ at {}",
                item.remote
            )));
        }
        total += n as u64;
    }
    if total != item.size
        || remote
            .read(&mut right[..1])
            .map_err(|e| remote_io_fail(sftp, e))?
            != 0
    {
        return Err(Fail::Item(format!(
            "Upload verification failed: file size changed at {}",
            item.remote
        )));
    }
    Ok(())
}

enum Outcome {
    Done,
    Skipped,
}

struct Buffers {
    data: Vec<u8>,
    verify: Vec<u8>,
}

fn upload_file(
    shared: &Shared<'_>,
    conn: &mut Conn<'_>,
    request: &BatchRequest,
    item: &Item,
    buffers: &mut Buffers,
) -> std::result::Result<Outcome, Fail> {
    let existing = retrying(shared, conn, &|| 0, |conn| {
        let sftp = conn.sftp()?;
        remote_stat_fail(sftp, &item.remote)
    })?;
    if let Some(stat) = &existing {
        if stat.is_dir() || stat.file_type() == ssh2::FileType::Symlink {
            return Err(Fail::Item(format!(
                "Refusing to replace folder or link: {}",
                item.remote
            )));
        }
        match request.policy.as_str() {
            "skip" => return Ok(Outcome::Skipped),
            "different" if stat.size == Some(item.size) => return Ok(Outcome::Skipped),
            _ => {}
        }
    }
    let perm = existing.as_ref().and_then(|s| s.perm).unwrap_or(0o644) as i32 & 0o777;
    let temp = staging_path(&item.remote, "part");
    let mut source = fs::File::open(&item.local).map_err(|e| local_fail(&item.local, e))?;
    let written = AtomicU64::new(0);
    // `created`: the staging file may exist on the server (cleanup needed).
    // `opened`: a handle was obtained once, so later attempts resume it.
    let mut created = false;
    let mut opened = false;
    let result = (|| -> std::result::Result<(), Fail> {
        retrying(shared, conn, &|| written.load(Ordering::Relaxed), |conn| {
            let sftp = conn.sftp()?;
            let mut target = if !opened {
                created = true;
                // The staging name is unique, so truncating is safe and also
                // covers an OPEN whose reply was lost in a dropped connection.
                let file = sftp
                    .open_mode(
                        Path::new(&temp),
                        ssh2::OpenFlags::WRITE
                            | ssh2::OpenFlags::CREATE
                            | ssh2::OpenFlags::TRUNCATE,
                        perm,
                        ssh2::OpenType::File,
                    )
                    .map_err(ssh_fail)?;
                opened = true;
                file
            } else {
                // Resume: keep what the server already has and continue there.
                let mut file = sftp
                    .open_mode(
                        Path::new(&temp),
                        ssh2::OpenFlags::WRITE,
                        perm,
                        ssh2::OpenType::File,
                    )
                    .map_err(ssh_fail)?;
                let on_server = file.stat().map_err(ssh_fail)?.size.unwrap_or(0);
                let done = written.load(Ordering::Relaxed);
                let resume_at = done.min(on_server);
                if resume_at < done {
                    shared.remove_bytes(done - resume_at);
                    written.store(resume_at, Ordering::Relaxed);
                }
                file.seek(SeekFrom::Start(resume_at))
                    .map_err(|e| remote_io_fail(sftp, e))?;
                file
            };
            let offset = written.load(Ordering::Relaxed);
            source
                .seek(SeekFrom::Start(offset))
                .map_err(|e| local_fail(&item.local, e))?;
            loop {
                check_fail(shared.cancel)?;
                let n = source
                    .read(&mut buffers.data)
                    .map_err(|e| local_fail(&item.local, e))?;
                if n == 0 {
                    break;
                }
                target
                    .write_all(&buffers.data[..n])
                    .map_err(|e| remote_io_fail(sftp, e))?;
                written.fetch_add(n as u64, Ordering::Relaxed);
                shared.add_bytes(n as u64);
            }
            target.close().map_err(ssh_fail)?;
            let stored = sftp
                .stat(Path::new(&temp))
                .map_err(ssh_fail)?
                .size
                .unwrap_or(0);
            let sent = written.load(Ordering::Relaxed);
            if stored != sent {
                // The server lost acknowledged data (e.g. dropped mid-flush).
                return Err(Fail::Transport(format!(
                    "Server stored {stored} of {sent} bytes"
                )));
            }
            Ok(())
        })?;
        let sent = written.load(Ordering::Relaxed);
        shared.adjust_total(item.size, sent);
        check_fail(shared.cancel)?;
        let sftp = conn.sftp()?;
        commit_remote(
            sftp,
            &temp,
            &item.remote,
            request.policy != "skip" && existing.is_some(),
        )
        .map_err(Fail::Item)?;
        if let Some(mtime) = item.mtime {
            let _ = sftp.setstat(
                Path::new(&item.remote),
                ssh2::FileStat {
                    size: None,
                    uid: None,
                    gid: None,
                    perm: None,
                    atime: Some(mtime),
                    mtime: Some(mtime),
                },
            );
        }
        Ok(())
    })();
    if let Err(error) = result {
        if created {
            if let Ok(sftp) = conn.sftp() {
                let _ = sftp.unlink(Path::new(&temp));
            }
        }
        shared.remove_bytes(written.load(Ordering::Relaxed));
        return Err(error);
    }
    if request.verify {
        // A successful write/rename response alone is not proof that the
        // requested destination contains the bytes that were selected.
        shared.update(false, |p| {
            p.current = format!("Verifying {}", item.remote);
        });
        retrying(shared, conn, &|| 0, |conn| {
            let sftp = conn.sftp()?;
            verify_upload(
                sftp,
                item,
                shared.cancel,
                &mut buffers.data,
                &mut buffers.verify,
            )
        })?;
    }
    Ok(Outcome::Done)
}

fn download_file(
    shared: &Shared<'_>,
    conn: &mut Conn<'_>,
    request: &BatchRequest,
    item: &Item,
    buffers: &mut Buffers,
) -> std::result::Result<Outcome, Fail> {
    if let Ok(metadata) = fs::symlink_metadata(&item.local) {
        if linked(&metadata) || !metadata.is_file() {
            return Err(Fail::Item(format!(
                "Refusing to replace local folder or link: {}",
                item.local.display()
            )));
        }
        match request.policy.as_str() {
            "skip" => return Ok(Outcome::Skipped),
            "different" if metadata.len() == item.size => return Ok(Outcome::Skipped),
            _ => {}
        }
    }
    let temp = item
        .local
        .with_file_name(format!(".shelldock-{}.part", uuid::Uuid::new_v4()));
    let mut target = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .map_err(|e| local_fail(&temp, e))?;
    let written = AtomicU64::new(0);
    let mut stalls = 0;
    let mut restarts = 0;
    let mut rounds = 0;
    let result = (|| -> std::result::Result<(), Fail> {
        retrying(shared, conn, &|| written.load(Ordering::Relaxed), |conn| {
            let sftp = conn.sftp()?;
            let mut source = sftp.open(Path::new(&item.remote)).map_err(ssh_fail)?;
            loop {
                rounds += 1;
                let offset = written.load(Ordering::Relaxed);
                source
                    .seek(SeekFrom::Start(offset))
                    .map_err(|e| remote_io_fail(sftp, e))?;
                loop {
                    check_fail(shared.cancel)?;
                    let n = source
                        .read(&mut buffers.data)
                        .map_err(|e| remote_io_fail(sftp, e))?;
                    if n == 0 {
                        break;
                    }
                    target
                        .write_all(&buffers.data[..n])
                        .map_err(|e| local_fail(&temp, e))?;
                    written.fetch_add(n as u64, Ordering::Relaxed);
                    shared.add_bytes(n as u64);
                }
                // EOF must match the server's current size. A short read means
                // the stream ended early; a size change means the file was
                // rewritten while it was being copied.
                let size = source.stat().map_err(ssh_fail)?.size.unwrap_or(0);
                let done = written.load(Ordering::Relaxed);
                if size == done {
                    return Ok(());
                }
                if size > done {
                    // Either the stream ended early or the file is growing
                    // (e.g. a live log). Keep reading while it makes progress.
                    if done == offset {
                        stalls += 1;
                        if stalls >= 3 {
                            return Err(Fail::Item(format!(
                                "The server ended the file early: received {done} of {size} bytes"
                            )));
                        }
                    } else if rounds > 50 {
                        // Grows faster than it can be copied: keep the snapshot.
                        return Ok(());
                    }
                } else {
                    restarts += 1;
                    if restarts > 2 {
                        return Err(Fail::Item(
                            "The file kept changing on the server during the download.".into(),
                        ));
                    }
                    target.set_len(0).map_err(|e| local_fail(&temp, e))?;
                    target
                        .seek(SeekFrom::Start(0))
                        .map_err(|e| local_fail(&temp, e))?;
                    shared.remove_bytes(done);
                    written.store(0, Ordering::Relaxed);
                }
            }
        })?;
        let done = written.load(Ordering::Relaxed);
        shared.adjust_total(item.size, done);
        target.flush().map_err(|e| local_fail(&temp, e))?;
        if let Some(mtime) = item.mtime {
            let _ = target.set_modified(UNIX_EPOCH + Duration::from_secs(mtime));
        }
        check_fail(shared.cancel)?;
        Ok(())
    })();
    drop(target);
    let result = result.and_then(|_| {
        if request.policy == "skip" && fs::symlink_metadata(&item.local).is_ok() {
            return Err(Fail::Item(format!(
                "Destination file appeared during transfer: {}",
                item.local.display()
            )));
        }
        fs::rename(&temp, &item.local).map_err(|e| local_fail(&item.local, e))
    });
    if let Err(error) = result {
        let _ = fs::remove_file(&temp);
        shared.remove_bytes(written.load(Ordering::Relaxed));
        return Err(error);
    }
    Ok(Outcome::Done)
}

fn display_path(request: &BatchRequest, item: &Item) -> String {
    if request.upload {
        item.local.to_string_lossy().into_owned()
    } else {
        item.remote.clone()
    }
}

fn worker(
    shared: &Shared<'_>,
    mut conn: Conn<'_>,
    request: &BatchRequest,
    items: &[Item],
    queue: &Mutex<std::collections::VecDeque<usize>>,
    first: bool,
) {
    // Extra workers are an optimisation: if the server refuses another
    // connection, the remaining workers simply carry the queue.
    if !first && conn.sftp().is_err() {
        return;
    }
    let mut buffers = Buffers {
        data: vec![0u8; CHUNK],
        verify: if request.upload && request.verify {
            vec![0u8; CHUNK]
        } else {
            Vec::new()
        },
    };
    loop {
        if shared.aborted() {
            return;
        }
        let Some(index) = queue.lock().unwrap().pop_front() else {
            return;
        };
        let item = &items[index];
        let label = display_path(request, item);
        shared.update(true, |p| p.current = label.clone());
        let outcome = if request.upload {
            upload_file(shared, &mut conn, request, item, &mut buffers)
        } else {
            download_file(shared, &mut conn, request, item, &mut buffers)
        };
        match outcome {
            Ok(Outcome::Done) => shared.update(false, |p| p.completed_files += 1),
            Ok(Outcome::Skipped) => shared.update(false, |p| p.skipped_files += 1),
            Err(Fail::Item(message)) => shared.record_failure(&label, &message),
            Err(Fail::Fatal(message)) => {
                shared.set_fatal(message);
                return;
            }
            // Retries were exhausted inside the file or the link dropped right
            // at commit; the next file reconnects on its own.
            Err(Fail::Transport(message)) => {
                conn.reset();
                shared.record_failure(&label, &message);
            }
            Err(Fail::Cancelled) => return,
        }
    }
}

fn plan_batch(
    request: &BatchRequest,
    cancel: &AtomicBool,
    report: &(dyn Fn(&BatchProgress) + Sync),
    conn: &mut Conn<'_>,
) -> std::result::Result<(Vec<Item>, BatchProgress), Fail> {
    let destination = Path::new(&request.destination);
    if !request.upload && !destination.is_dir() {
        return Err(Fail::Fatal(
            "Choose an existing local destination folder.".into(),
        ));
    }
    let mut attempt = 0usize;
    loop {
        let mut items = Vec::new();
        let mut state = BatchProgress {
            status: "planning".into(),
            verification: if request.upload && request.verify {
                "content".into()
            } else {
                "size".into()
            },
            ..Default::default()
        };
        let mut roots = std::collections::HashSet::new();
        let outcome = (|| -> std::result::Result<(), Fail> {
            let mut plan = PlanContext {
                items: &mut items,
                state: &mut state,
                cancel,
                last_report: Instant::now(),
                report,
            };
            for source in &request.sources {
                if request.upload {
                    let path = Path::new(source);
                    let filename = path
                        .file_name()
                        .and_then(|v| v.to_str())
                        .ok_or_else(|| Fail::Fatal("Cannot transfer a filesystem root.".into()))?;
                    validate_name(filename).map_err(Fail::Fatal)?;
                    if !roots.insert(filename.to_owned()) {
                        return Err(Fail::Fatal(
                            "Selected roots have duplicate names. Transfer them separately.".into(),
                        ));
                    }
                    plan_upload(
                        path,
                        remote_join(&request.destination, filename),
                        &mut plan,
                        0,
                    )?;
                } else {
                    let filename = remote_item_name(source).map_err(Fail::Fatal)?;
                    download_name(filename).map_err(Fail::Fatal)?;
                    if !roots.insert(filename.to_owned()) {
                        return Err(Fail::Fatal("Selected roots have duplicate names.".into()));
                    }
                    let sftp = conn.sftp()?;
                    plan_download(sftp, source, destination.join(filename), None, &mut plan, 0)?;
                }
            }
            Ok(())
        })();
        match outcome {
            Ok(()) => return Ok((items, state)),
            Err(Fail::Transport(reason)) if attempt < RETRY_DELAYS.len() => {
                conn.reset();
                report(&BatchProgress {
                    status: "reconnecting".into(),
                    message: Some(format!(
                        "Connection lost while scanning — reconnecting (attempt {} of {})… {reason}",
                        attempt + 1,
                        RETRY_DELAYS.len()
                    )),
                    ..Default::default()
                });
                sleep_cancellable(RETRY_DELAYS[attempt], cancel)?;
                attempt += 1;
            }
            Err(Fail::Transport(reason)) => {
                return Err(Fail::Fatal(format!(
                    "The connection could not be restored: {reason}"
                )))
            }
            Err(other) => return Err(other),
        }
    }
}

pub fn run_batch(
    ctx: &Context,
    request: &BatchRequest,
    cancel: &AtomicBool,
    report: impl Fn(&BatchProgress) + Sync,
) -> Result<BatchProgress> {
    if request.sources.is_empty() {
        return Err("Select files or folders to transfer.".into());
    }
    if !["skip", "replace", "different"].contains(&request.policy.as_str()) {
        return Err("Select Skip or Replace for existing files.".into());
    }
    let report: &(dyn Fn(&BatchProgress) + Sync) = &report;
    report(&BatchProgress {
        status: "planning".into(),
        ..Default::default()
    });
    check(cancel)?;
    let mut planner = Conn::new(ctx);
    let planned = plan_batch(request, cancel, report, &mut planner);
    let (items, mut state) = match planned {
        Ok(value) => value,
        Err(Fail::Cancelled) => {
            report(&BatchProgress {
                status: "cancelled".into(),
                ..Default::default()
            });
            return Err("Transfer cancelled.".into());
        }
        Err(Fail::Transport(m)) | Err(Fail::Item(m)) | Err(Fail::Fatal(m)) => {
            report(&BatchProgress {
                status: "failed".into(),
                message: Some(m.clone()),
                errors: vec![m.clone()],
                ..Default::default()
            });
            return Err(m);
        }
    };
    state.status = "transferring".into();
    state.current.clear();
    let shared = Shared::new(state, report, cancel);
    shared.emit(true);

    // Folders first, in plan order, so every file has its parent.
    let directories_ok = (|| -> std::result::Result<(), Fail> {
        for item in items.iter().filter(|i| i.directory) {
            check_fail(cancel)?;
            shared.update(false, |p| p.current = display_path(request, item));
            if request.upload {
                retrying(&shared, &mut planner, &|| 0, |conn| {
                    let sftp = conn.sftp()?;
                    match remote_stat_fail(sftp, &item.remote)? {
                        Some(stat) if stat.is_dir() => Ok(()),
                        Some(_) => Err(Fail::Fatal(format!(
                            "A non-folder already exists at {}",
                            item.remote
                        ))),
                        None => match sftp.mkdir(Path::new(&item.remote), 0o755) {
                            Ok(()) => Ok(()),
                            Err(e) if is_transport_error(&e) => Err(ssh_fail(e)),
                            Err(e) => {
                                // A retried mkdir may already have succeeded.
                                let exists = remote_stat_fail(sftp, &item.remote)?
                                    .is_some_and(|s| s.is_dir());
                                if exists {
                                    Ok(())
                                } else {
                                    Err(Fail::Fatal(format!("Cannot create {}: {e}", item.remote)))
                                }
                            }
                        },
                    }
                })?;
            } else {
                if let Ok(metadata) = fs::symlink_metadata(&item.local) {
                    if linked(&metadata) || !metadata.is_dir() {
                        return Err(Fail::Fatal(format!(
                            "Local destination contains a link or non-folder: {}",
                            item.local.display()
                        )));
                    }
                }
                fs::create_dir_all(&item.local).map_err(|e| match local_fail(&item.local, e) {
                    Fail::Item(m) => Fail::Fatal(m),
                    other => other,
                })?;
            }
        }
        Ok(())
    })();
    match directories_ok {
        Ok(()) => {}
        Err(Fail::Cancelled) => {}
        Err(Fail::Transport(m)) | Err(Fail::Item(m)) | Err(Fail::Fatal(m)) => shared.set_fatal(m),
    }

    let files: std::collections::VecDeque<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, i)| !i.directory)
        .map(|(index, _)| index)
        .collect();
    let workers = (request.workers.unwrap_or(4) as usize)
        .clamp(1, MAX_WORKERS)
        .min(files.len().max(1));
    let queue = Mutex::new(files);
    if !shared.aborted() {
        thread::scope(|scope| {
            let shared = &shared;
            let queue = &queue;
            let items = &items;
            let mut planner = Some(planner);
            for index in 0..workers {
                let conn = if index == 0 {
                    planner.take().unwrap_or_else(|| Conn::new(ctx))
                } else {
                    Conn::new(ctx)
                };
                scope.spawn(move || worker(shared, conn, request, items, queue, index == 0));
            }
        });
    }

    let fatal = shared.fatal.lock().unwrap().clone();
    let mut final_state = shared.snapshot();
    final_state.current.clear();
    final_state.message = None;
    let outcome = if cancel.load(Ordering::Relaxed) {
        final_state.status = "cancelled".into();
        Err("Transfer cancelled.".to_string())
    } else if let Some(message) = fatal {
        final_state.status = "failed".into();
        final_state.message = Some(message.clone());
        if final_state.errors.len() < MAX_REPORTED_ERRORS {
            final_state.errors.push(message.clone());
        }
        Err(message)
    } else if final_state.failed_files > 0 {
        final_state.status = "failed".into();
        let first = final_state.errors.first().cloned().unwrap_or_default();
        let message = format!(
            "{} of {} files failed. {first}",
            final_state.failed_files, final_state.total_files
        );
        final_state.message = Some(message.clone());
        Err(message)
    } else {
        final_state.status = "completed".into();
        Ok(())
    };
    report(&final_state);
    outcome.map(|_| final_state)
}

#[tauri::command]
pub async fn transfer_batch(
    state: State<'_, Backend>,
    id: String,
    request: BatchRequest,
    progress: Channel<BatchProgress>,
) -> Result<BatchProgress> {
    let ctx = context(&state, &id)?;
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let mut jobs = state.transfers.lock().map_err(err)?;
        if jobs.contains_key(&request.job_id) {
            return Err("Transfer already exists.".into());
        }
        jobs.insert(request.job_id.clone(), cancel.clone());
    }
    let key = request.job_id.clone();
    let result = blocking(move || {
        run_batch(&ctx, &request, &cancel, |value| {
            let _ = progress.send(value.clone());
        })
    })
    .await;
    state.transfers.lock().map_err(err)?.remove(&key);
    result
}
#[tauri::command]
pub fn cancel_transfer(state: State<Backend>, job_id: String) -> Result<()> {
    if let Some(cancel) = state.transfers.lock().map_err(err)?.get(&job_id) {
        cancel.store(true, Ordering::Relaxed);
    }
    Ok(())
}

pub fn sha256_reader(reader: &mut dyn Read) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let n = reader.read(&mut buffer).map_err(err)?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[tauri::command]
pub async fn local_checksum(path: String) -> Result<String> {
    blocking(move || {
        let mut file = fs::File::open(&path).map_err(err)?;
        if file.metadata().map_err(err)?.is_dir() {
            return Err("Checksums are only available for files.".into());
        }
        sha256_reader(&mut file)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn local_browser_lists_and_sorts_directories() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("test.txt"), b"hello").unwrap();
        fs::create_dir(dir.path().join("folder")).unwrap();
        let listing = browse(dir.path()).unwrap();
        assert_eq!(listing.entries.len(), 2);
        assert!(listing.entries[0].directory);
        assert_eq!(listing.entries[1].size, 5);
        assert!(listing.parent.is_some());
    }
    #[test]
    fn rejects_traversal_filenames() {
        for value in ["..", ".", "a/b", "a\\b", ""] {
            assert!(validate_name(value).is_err());
        }
    }
    #[test]
    fn local_rename_and_recursive_delete_keep_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.txt");
        let kept = dir.path().join("keep.txt");
        fs::write(&first, b"rename contents").unwrap();
        fs::write(&kept, b"do not overwrite").unwrap();
        let paths = vec![first.to_string_lossy().into_owned()];
        assert!(local_operation("rename", &paths, Some("keep.txt")).is_err());
        assert!(local_operation("rename", &paths, Some("../escape.txt")).is_err());
        local_operation("rename", &paths, Some("renamed.txt")).unwrap();
        let renamed = dir.path().join("renamed.txt");
        assert_eq!(fs::read(&renamed).unwrap(), b"rename contents");
        let folder = dir.path().join("nested");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("child.txt"), b"child").unwrap();
        local_operation(
            "delete",
            &[
                renamed.to_string_lossy().into(),
                folder.to_string_lossy().into(),
            ],
            None,
        )
        .unwrap();
        assert!(!renamed.exists());
        assert!(!folder.exists());
        assert_eq!(fs::read(kept).unwrap(), b"do not overwrite");
        assert!(local_operation("delete", &[String::from("C:\\")], None).is_err());
    }
    #[test]
    fn local_mkdir_and_copy_keep_existing_files() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let file = src.path().join("notes.yml");
        fs::write(&file, b"a: 1").unwrap();
        local_operation("mkdir", &[dst.path().to_string_lossy().into()], Some("sub")).unwrap();
        assert!(dst.path().join("sub").is_dir());
        local_operation(
            "copy",
            &[file.to_string_lossy().into()],
            Some(&dst.path().to_string_lossy()),
        )
        .unwrap();
        fs::write(dst.path().join("notes.yml"), b"existing").unwrap();
        local_operation(
            "copy",
            &[file.to_string_lossy().into()],
            Some(&dst.path().to_string_lossy()),
        )
        .unwrap();
        assert_eq!(fs::read(dst.path().join("notes.yml")).unwrap(), b"existing");
        assert_eq!(
            fs::read(dst.path().join("notes copy 2.yml")).unwrap(),
            b"a: 1"
        );
    }
}
