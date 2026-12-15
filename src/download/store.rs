//! Where downloads land on this machine: the destination folder, the partial file written into
//! it, the rename to a final name that never replaces anything, and the record of partial files
//! that lets the next launch clean up after a killed app.
//!
//! Every filesystem operation after the folder is opened is relative to its file descriptor, so a
//! folder swapped for a symlink (or anything else) afterwards cannot redirect a write. The folder
//! itself is opened without following a symlink in its last component. Components above it are
//! resolved as the system resolves them: they are the user's own configuration.
use crate::download::name;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{CStr, CString, OsStr},
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::io::AsyncWriteExt;

/// Ends the name of every partial file.
pub const PARTIAL_SUFFIX: &str = ".rex-part";
/// The most names tried for one file before giving up on finding a free one.
const MAX_NUMBERED: u32 = 10_000;
/// A UUID is 36 bytes; the partial name is `.` + name + `.` + uuid + `.rex-part`.
const PARTIAL_OVERHEAD: usize = 1 + 1 + 36 + PARTIAL_SUFFIX.len();

fn c_string(bytes: &[u8]) -> io::Result<CString> {
    CString::new(bytes).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn check(result: libc::c_int) -> io::Result<libc::c_int> {
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn open_directory(path: &Path) -> io::Result<OwnedFd> {
    let c = c_string(path.as_os_str().as_bytes())?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    let fd = check(unsafe { libc::open(c.as_ptr(), flags) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn unlink_at(dir: RawFd, name: &CStr) -> io::Result<()> {
    check(unsafe { libc::unlinkat(dir, name.as_ptr(), 0) }).map(drop)
}

struct Dir {
    fd: OwnedFd,
    path: PathBuf,
}

/// A folder opened for writing downloads. Cheap to clone; clones share the descriptor.
#[derive(Clone)]
pub struct Destination {
    dir: Arc<Dir>,
}

impl std::fmt::Debug for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Destination").field(&self.dir.path).finish()
    }
}

impl Destination {
    /// Opens `path`, which must be an absolute path to an existing folder that is not a symbolic
    /// link. A link is refused, with the folder it points to in the message.
    pub fn open(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "The download folder must be an absolute path, not {}",
            path.display()
        );
        ensure!(
            !path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir)),
            "The download folder can't contain \"..\": {}",
            path.display()
        );
        // Components drops a trailing slash, which would make the system follow a final symlink.
        let clean: PathBuf = path.components().collect();
        match open_directory(&clean) {
            Ok(fd) => Ok(Self {
                dir: Arc::new(Dir { fd, path: clean }),
            }),
            Err(error) => {
                let shown = clean.display();
                if let Ok(meta) = std::fs::symlink_metadata(&clean)
                    && meta.file_type().is_symlink()
                {
                    return Err(match std::fs::canonicalize(&clean) {
                        Ok(real) => anyhow::anyhow!(
                            "{shown} is a symbolic link, and downloads are never saved through one. Use {} instead.",
                            real.display()
                        ),
                        Err(_) => anyhow::anyhow!(
                            "{shown} is a symbolic link, and downloads are never saved through one."
                        ),
                    });
                }
                Err(match error.kind() {
                    io::ErrorKind::NotFound => anyhow::anyhow!("{shown} doesn't exist."),
                    io::ErrorKind::PermissionDenied => {
                        anyhow::anyhow!("{shown} can't be opened: permission denied.")
                    }
                    _ if error.raw_os_error() == Some(libc::ENOTDIR) => {
                        anyhow::anyhow!("{shown} isn't a folder.")
                    }
                    _ => anyhow::Error::new(error).context(format!("{shown} can't be opened")),
                })
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.dir.path
    }

    /// Bytes available to this user on the folder's filesystem.
    #[allow(clippy::useless_conversion)] // the statvfs fields are u32 on 32-bit targets
    pub fn free_space(&self) -> io::Result<u64> {
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        check(unsafe { libc::fstatvfs(self.dir.fd.as_raw_fd(), &mut stat) })?;
        Ok(u64::from(stat.f_bavail).saturating_mul(u64::from(stat.f_frsize)))
    }

    /// Creates the partial file for a download of `final_name` (already sanitized), recording
    /// it in `records` first. The file is exclusive, never follows a symlink, and is private to
    /// the user until it is finished.
    pub fn create_partial(&self, final_name: &str, records: &Records) -> Result<Partial> {
        ensure!(
            name::is_component(final_name),
            "{final_name:?} is not a file name"
        );
        let uuid = crate::upload::new_uuid()?;
        let stem = name::fit(final_name, name::MAX_NAME - PARTIAL_OVERHEAD);
        let partial = format!(".{stem}.{uuid}{PARTIAL_SUFFIX}");
        debug_assert!(partial.len() <= name::MAX_NAME);
        let c = c_string(partial.as_bytes())?;
        // A record that outlives a failed create is harmless; a file without one is not: after a
        // crash nothing would ever delete it. So no record, no file.
        records.add(&self.dir.path, &partial).with_context(|| {
            format!("Can't record the download in {}", records.path().display())
        })?;
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let fd =
            match check(unsafe { libc::openat(self.dir.fd.as_raw_fd(), c.as_ptr(), flags, 0o600) })
            {
                Ok(fd) => fd,
                Err(error) => {
                    records.remove(&self.dir.path, &partial);
                    return Err(error)
                        .with_context(|| format!("Can't save into {}", self.dir.path.display()));
                }
            };
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        Ok(Partial {
            dir: self.dir.clone(),
            name: partial,
            file: Some(tokio::fs::File::from_std(file)),
            records: records.clone(),
            written: 0,
            done: false,
        })
    }
}

/// How a finished partial file takes its final name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// `renameat2` with `RENAME_NOREPLACE`, and `linkat` plus `unlinkat` on a filesystem that
    /// doesn't support the flag.
    Auto,
    /// Always `linkat` plus `unlinkat`.
    Link,
    /// `Link`, but the `unlinkat` of the partial name fails, as it can on an odd filesystem.
    #[cfg(test)]
    LinkUnlinkFails,
}

/// A download in progress, on disk. Deleted when dropped unless [`Partial::finish`] succeeded.
pub struct Partial {
    dir: Arc<Dir>,
    name: String,
    file: Option<tokio::fs::File>,
    records: Records,
    written: u64,
    done: bool,
}

impl Partial {
    pub fn file_name(&self) -> &str {
        &self.name
    }

    pub fn written(&self) -> u64 {
        self.written
    }

    pub async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        let file = self.file.as_mut().ok_or(io::ErrorKind::BrokenPipe)?;
        file.write_all(bytes).await?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// Writes everything to disk, sets the mode to 0644 less the umask (never executable), and
    /// moves the file to `final_name`, or `final_name (1)` and so on if it exists. Nothing is
    /// ever replaced. Returns the path it was saved at.
    pub async fn finish(self, final_name: &str) -> Result<PathBuf> {
        self.finish_with(final_name, Placement::Auto).await
    }

    pub async fn finish_with(mut self, final_name: &str, how: Placement) -> Result<PathBuf> {
        ensure!(
            name::is_component(final_name),
            "{final_name:?} is not a file name"
        );
        let mut file = self.file.take().context("The download file is closed")?;
        file.flush().await.context("Writing the file")?;
        file.sync_all().await.context("Writing the file to disk")?;
        let mode = 0o644 & !crate::platform::process::umask();
        check(unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) })
            .context("Setting file permissions")?;
        drop(file);
        let dir = self.dir.fd.as_raw_fd();
        let from = c_string(self.name.as_bytes())?;
        for n in 0..MAX_NUMBERED {
            let candidate = name::numbered(final_name, n);
            let to = c_string(candidate.as_bytes())?;
            match place(dir, &from, &to, how) {
                Ok(partial_removed) => {
                    self.done = true;
                    // The file is saved. If its partial name could not be removed it is a
                    // second hard link to the same data: keep the record, so that the next
                    // launch deletes that name (and only that name).
                    if partial_removed {
                        self.records.remove(&self.dir.path, &self.name);
                    } else {
                        log::warn!(
                            "the partial name {} of a saved download could not be removed",
                            self.name
                        );
                    }
                    return Ok(self.dir.path.join(candidate));
                }
                Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Can't save into {}", self.dir.path.display()));
                }
            }
        }
        bail!(
            "Too many files named {final_name} in {}",
            self.dir.path.display()
        )
    }

    /// Deletes the file now.
    pub fn discard(self) {}
}

impl Drop for Partial {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.file = None;
        if let Ok(name) = c_string(self.name.as_bytes()) {
            let _ = unlink_at(self.dir.fd.as_raw_fd(), &name);
        }
        self.records.remove(&self.dir.path, &self.name);
    }
}

/// Gives the finished file its final name without replacing anything. `Ok(true)` when the
/// partial name is gone, `Ok(false)` when the file is saved but the partial name remains as a
/// second hard link (only the link-and-unlink fallback can leave it).
fn place(dir: RawFd, from: &CStr, to: &CStr, how: Placement) -> io::Result<bool> {
    if how == Placement::Auto {
        match crate::platform::fs::rename_no_replace(dir, from, to) {
            Ok(()) => return Ok(true),
            // The system, the filesystem or an old kernel can't: link and unlink instead.
            Err(error) if crate::platform::fs::no_replace_unsupported(&error) => {}
            Err(error) => return Err(error),
        }
    }
    // linkat fails if the name exists and never replaces it.
    check(unsafe { libc::linkat(dir, from.as_ptr(), dir, to.as_ptr(), 0) })?;
    // The file is saved. A partial name that can't be removed is reported, and its record kept
    // for the next launch.
    #[cfg(test)]
    if how == Placement::LinkUnlinkFails {
        return Ok(false);
    }
    Ok(unlink_at(dir, from).is_ok())
}

// -- Folder choice --------------------------------------------------------------------------

fn home_dir() -> PathBuf {
    crate::platform::dirs::home()
}

fn config_home() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir().join(".config"))
}

/// The XDG download folder, as `xdg-user-dir DOWNLOAD` reports it from `user-dirs.dirs`, else
/// `~/Downloads`.
pub fn default_directory() -> PathBuf {
    default_directory_in(&home_dir(), &config_home())
}

pub fn default_directory_in(home: &Path, config_home: &Path) -> PathBuf {
    let fallback = home.join("Downloads");
    let Ok(text) = std::fs::read_to_string(config_home.join("user-dirs.dirs")) else {
        return fallback;
    };
    let value = text.lines().find_map(|line| {
        let value = line.trim().strip_prefix("XDG_DOWNLOAD_DIR=")?;
        Some(value.trim().trim_matches('"').to_owned())
    });
    let Some(value) = value else {
        return fallback;
    };
    let path = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(&value),
    };
    // xdg-user-dirs points a disabled directory at $HOME itself.
    if !path.is_absolute() || path == home || path.components().count() == 1 {
        return fallback;
    }
    path.components().collect()
}

/// A folder as a person writes it in a setting: absolute, or starting with `~`.
pub fn expand_home(text: &str) -> PathBuf {
    match text.strip_prefix('~') {
        Some("") => home_dir(),
        Some(rest) if rest.starts_with('/') => home_dir().join(rest.trim_start_matches('/')),
        _ => PathBuf::from(text),
    }
}

// -- Records ---------------------------------------------------------------------------------

/// One partial file the app has created and not finished or deleted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub dir: PathBuf,
    pub name: String,
    /// The process that owns it, so a second running app's files are not taken for leftovers.
    pub pid: u32,
    pub started: u64,
    /// When the record was made, in seconds since the epoch. Records written before this field
    /// existed have 0: they count as new when first seen by a cleanup (see
    /// [`Records::clean_up_leftovers`]).
    #[serde(default)]
    pub created: u64,
}

/// How long a leftover that can't be dealt with (its folder isn't there, say) is remembered.
const KEEP_UNREACHABLE: u64 = 30 * 24 * 60 * 60;

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct RecordFile {
    partials: Vec<Record>,
}

/// `downloads.json` in the state folder ([`crate::platform::dirs::state`]): the partial files
/// this app has made. Only these
/// are ever deleted after a crash, and only if they still look like a partial file. Updates are
/// serialised within the process; two running apps updating the file at the same instant can
/// still lose an entry (the file is replaced whole, never half written).
#[derive(Clone, Debug)]
pub struct Records {
    path: PathBuf,
}

impl Default for Records {
    fn default() -> Self {
        Self::at(crate::platform::dirs::state().join("downloads.json"))
    }
}

/// Serialises every load-modify-save of a records file in this process: each host runs on its
/// own thread, and two of them starting or ending a download at once must not lose each other's
/// entries. (A second running app is not covered; see [`Records`].)
static RECORDS_LOCK: Mutex<()> = Mutex::new(());
static TEMPORARIES: AtomicU64 = AtomicU64::new(0);

fn records_lock() -> std::sync::MutexGuard<'static, ()> {
    RECORDS_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl Record {
    /// Whether the client that made this partial file is still running, so the file is
    /// left alone. A wrong "no" deletes a download in progress, so doubt counts as yes: a
    /// record made where the start time could not be read is running for as long as any
    /// process has its id.
    fn running(&self) -> bool {
        use crate::platform::process;
        if self.started == 0 {
            return process::exists(self.pid);
        }
        process::start_time(self.pid) == Some(self.started)
    }
}

impl Records {
    pub fn at(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> RecordFile {
        std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self, file: &RecordFile) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // A name of its own per save, so no two writers ever share a temporary file.
        let temporary = self.path.with_extension(format!(
            "json.tmp.{}.{}",
            std::process::id(),
            TEMPORARIES.fetch_add(1, Ordering::Relaxed)
        ));
        let written = std::fs::write(&temporary, serde_json::to_vec_pretty(file)?)
            .and_then(|()| std::fs::rename(&temporary, &self.path));
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        Ok(written?)
    }

    pub fn add(&self, dir: &Path, name: &str) -> Result<()> {
        let _lock = records_lock();
        let mut file = self.load();
        let pid = std::process::id();
        file.partials.push(Record {
            dir: dir.into(),
            name: name.into(),
            pid,
            started: crate::platform::process::start_time(pid).unwrap_or(0),
            created: unix_now(),
        });
        self.save(&file)
    }

    pub fn remove(&self, dir: &Path, name: &str) {
        let _lock = records_lock();
        let mut file = self.load();
        let before = file.partials.len();
        file.partials.retain(|r| !(r.dir == dir && r.name == name));
        if file.partials.len() != before
            && let Err(error) = self.save(&file)
        {
            log::warn!("download record not updated: {error:#}");
        }
    }

    pub fn list(&self) -> Vec<Record> {
        self.load().partials
    }

    /// At launch: deletes the partial files of apps that no longer run, and forgets them.
    /// Only recorded files are looked at; the folder is never listed. A record can delete only
    /// a regular file, directly inside the recorded folder, whose name has the form of a partial
    /// file; nothing is followed through a symlink. Returns what was deleted.
    ///
    /// A record is forgotten once its file is gone (deleted now, or already absent) or it can't
    /// be right (a folder that is not a plain folder, a name or file that is not a partial file of ours). One that couldn't be acted on, because its folder
    /// can't be opened (a drive that isn't mounted) or the file can't be removed, is kept for
    /// the next launch, and forgotten for good after 30 days.
    pub fn clean_up_leftovers(&self) -> Vec<PathBuf> {
        self.clean_up_leftovers_at(unix_now())
    }

    pub(crate) fn clean_up_leftovers_at(&self, now: u64) -> Vec<PathBuf> {
        let _lock = records_lock();
        let file = self.load();
        if file.partials.is_empty() {
            return Vec::new();
        }
        let mut keep = Vec::new();
        let mut deleted = Vec::new();
        for mut record in file.partials {
            if record.running() {
                keep.push(record);
                continue;
            }
            match delete_leftover(&record) {
                Leftover::Deleted(path) => deleted.push(path),
                Leftover::Done => {}
                Leftover::TryAgain => {
                    if record.created == 0 {
                        record.created = now;
                    }
                    if now.saturating_sub(record.created) <= KEEP_UNREACHABLE {
                        keep.push(record);
                    }
                }
            }
        }
        if let Err(error) = self.save(&RecordFile { partials: keep }) {
            log::warn!("download records not updated: {error:#}");
        }
        deleted
    }
}

/// Whether `name` is `.<name>.<uuid>.rex-part`, a single path component.
pub fn is_partial_name(name: &str) -> bool {
    let Some(inner) = name
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix(PARTIAL_SUFFIX))
    else {
        return false;
    };
    if name.len() > name::MAX_NAME || name.contains(['/', '\0']) || inner.len() < 38 {
        return false;
    }
    let (stem, uuid) = inner.split_at(inner.len() - 36);
    let Some(stem) = stem.strip_suffix('.') else {
        return false;
    };
    let groups: Vec<&str> = uuid.split('-').collect();
    !stem.is_empty()
        && groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && uuid
            .bytes()
            .all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// What became of a recorded leftover.
enum Leftover {
    /// Deleted just now.
    Deleted(PathBuf),
    /// Nothing more to do: the file is already gone, or the record can't be right (a folder or
    /// name that is not what the app made, a file that is not ours): nothing is deleted and it is
    /// never retried.
    Done,
    /// The file may still be there but couldn't be reached or removed this time.
    TryAgain,
}

fn delete_leftover(record: &Record) -> Leftover {
    if !record.dir.is_absolute()
        || record
            .dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        || !is_partial_name(&record.name)
    {
        return Leftover::Done;
    }
    let clean: PathBuf = record.dir.components().collect();
    let dir = match open_directory(&clean) {
        Ok(dir) => dir,
        // A symlink or a file where the folder was is not the folder the app opened.
        Err(e)
            if matches!(e.raw_os_error(), Some(code) if code == libc::ELOOP
                || code == libc::ENOTDIR
                || code == crate::platform::fs::NOFOLLOW_SYMLINK) =>
        {
            return Leftover::Done;
        }
        // Missing (a drive that isn't mounted), no permission, an I/O error: it may come back.
        Err(_) => return Leftover::TryAgain,
    };
    let Ok(name) = c_string(record.name.as_bytes()) else {
        return Leftover::Done;
    };
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    let seen = check(unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            &mut stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    });
    match seen {
        Ok(_) => {}
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Leftover::Done,
        Err(_) => return Leftover::TryAgain,
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG || stat.st_uid != unsafe { libc::geteuid() } {
        return Leftover::Done;
    }
    match unlink_at(dir.as_raw_fd(), &name) {
        Ok(()) => Leftover::Deleted(clean.join(OsStr::from_bytes(record.name.as_bytes()))),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Leftover::Done,
        Err(_) => Leftover::TryAgain,
    }
}
