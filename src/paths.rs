use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{Error, Result};

/// Per-process monotonic counter so concurrent in-process `write_private`
/// calls never share a temp filename.
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Environment override for the data directory, used by tests and power users.
const ENV_DATA_DIR: &str = "OVERDOSECD_DATA_DIR";

/// Resolves the directory that holds `projects.json`.
///
/// Precedence: `--data-dir` flag, `$OVERDOSECD_DATA_DIR`, platform data dir.
///
/// A value from the flag or the environment must be absolute: a relative one
/// resolves against whatever directory the shell is in, so a planted `cd`
/// target could choose which index is read and written (`OVERDOSECD_DATA_DIR=.`
/// used to create the index in the current directory).
pub fn resolve_data_dir(cli_override: Option<&Path>) -> Result<PathBuf> {
    if let Some(dir) = cli_override {
        return absolute("--data-dir", dir);
    }

    if let Some(value) = crate::dirs::os_env(ENV_DATA_DIR) {
        return absolute(
            "the data directory from $OVERDOSECD_DATA_DIR",
            Path::new(&value),
        );
    }

    let platform = crate::dirs::data_dir().ok_or_else(|| {
        Error::Storage("could not determine a data directory for overdosecd".into())
    })?;
    absolute("the platform data directory", &platform)
}

/// Requires an absolute path, naming where it came from in the error.
pub fn absolute(kind: &'static str, path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    Err(Error::RelativePath {
        kind,
        value: path.to_string_lossy().into_owned(),
    })
}

/// Refuses a store file that is a symbolic link.
///
/// A link can point into a directory someone else controls (the index, the
/// cache, the visit counters) or at a file whose lock they own; the files
/// themselves are re-created atomically, so replacing a link is safe only
/// when the user asked for it. A missing file is fine.
pub fn refuse_symlink(path: &Path, kind: &'static str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(Error::SymlinkedPath {
            kind,
            path: path.to_path_buf(),
        }),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Refuses an existing store file that is not a regular file.
///
/// Beyond symlinks, a FIFO, socket, device, or directory at `projects.db` or a
/// sidecar makes SQLite fall back to a blocking `O_RDONLY` open (a read-only
/// FIFO hangs every command, including `cd` and TAB completion). A missing
/// file is fine.
pub fn refuse_non_regular(path: &Path, kind: &'static str) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(Error::SymlinkedPath {
            kind,
            path: path.to_path_buf(),
        }),
        Ok(metadata) if !metadata.file_type().is_file() => Err(Error::Storage(format!(
            "refusing to use a non-regular file for the {kind}: {} (move it aside and let overdosecd recreate it)",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// A sibling name `name.<tag>-<stamp>[-N]` that does not exist yet.
///
/// Quarantine (`projects.json.corrupt-…`), JSON migration
/// (`projects.json.migrated-…`), and the SQLite pre-migration copy
/// (`projects.db.v1-…`) all keep the original file aside; the timestamp has
/// one-second resolution, so a numeric suffix is what keeps a second event
/// from overwriting the first forensic copy.
pub fn sibling_backup(path: &Path, tag: &str) -> PathBuf {
    let stamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut candidate = path.with_file_name(format!("{name}.{tag}-{stamp}"));
    let mut suffix = 1;
    while std::fs::symlink_metadata(&candidate).is_ok() {
        candidate = path.with_file_name(format!("{name}.{tag}-{stamp}-{suffix}"));
        suffix += 1;
    }
    candidate
}

/// Opens a regular file for reading, refusing symlinks and special files.
///
/// The open itself is `O_NOFOLLOW | O_NONBLOCK`: a metadata check followed by
/// a separate open re-resolves the path, so a cloned repository that swaps a
/// `.git` file for a FIFO between the two calls blocks the read (or streams a
/// device). The type and size are checked on the handle, after which a swap
/// can no longer change what is read. `Ok(None)` means "not a usable file";
/// `Err` is the open/metadata failure (NotFound included).
pub(crate) fn open_regular_io(path: &Path, cap: u64) -> io::Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > cap {
        return Ok(None);
    }
    Ok(Some(file))
}

/// [`open_regular_io`] for callers that treat every failure as absent.
pub(crate) fn open_regular(path: &Path, cap: u64) -> Option<std::fs::File> {
    open_regular_io(path, cap).ok().flatten()
}

/// Opens a regular file for reading, *following* a final-component symlink.
///
/// The store files must never follow a link, but a repository's `.git` files
/// and git's `include.path` targets are legitimately symlinked by dotfile
/// managers. The open is still `O_NONBLOCK` and the type/size are still
/// checked on the handle, so a FIFO or a giant file stays bounded; only the
/// `O_NOFOLLOW` refusal is dropped.
pub(crate) fn open_follow_io(path: &Path, cap: u64) -> io::Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > cap {
        return Ok(None);
    }
    Ok(Some(file))
}

/// The SQLite sidecar paths beside `db_path`, paired with human labels.
pub(crate) fn sqlite_sidecars(db_path: &Path) -> [(PathBuf, &'static str); 3] {
    let sidecar = |suffix: &str| {
        let mut name = db_path.as_os_str().to_os_string();
        name.push(suffix);
        PathBuf::from(name)
    };
    [
        (sidecar("-wal"), "SQLite WAL file"),
        (sidecar("-shm"), "SQLite shared-memory file"),
        (sidecar("-journal"), "SQLite journal file"),
    ]
}

/// Opens (or creates privately with mode `0600`) a lock file, refusing
/// symlinks (`O_NOFOLLOW`) and special files (`O_NONBLOCK` + `is_file()`).
///
/// On Linux, `O_WRONLY | O_NONBLOCK` on a readerless FIFO fails immediately
/// with `ENXIO` instead of hanging; with a reader, `metadata.is_file()`
/// returns `false` -> `Ok(None)`. A symlink fails with `ELOOP`.
pub(crate) fn open_lock_file(path: &Path) -> io::Result<Option<std::fs::File>> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    // Tighten pre-existing lock files left with wider permissions by older
    // releases (OpenOptions::mode only applies on creation).
    if metadata.permissions().mode() & 0o777 != 0o600 {
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    Ok(Some(file))
}

/// Reads a rebuildable JSON file through the hostile-file gate: a small
/// regular file, not a symlink, the size cap enforced by the read itself,
/// valid UTF-8 and JSON. `None` on any failure: the caller rebuilds.
pub fn read_rebuildable_json<T: serde::de::DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
) -> Option<T> {
    let mut raw = Vec::new();
    open_regular(path, max_bytes)?
        .take(max_bytes + 1)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.len() as u64 > max_bytes {
        return None;
    }
    let raw = String::from_utf8(raw).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Creates `path` and any missing parents, private (`0700`) on Unix.
///
/// The data directory holds indexed paths, jump history, and the
/// home-directory cache. A mode driven by the umask can leave it group- or
/// world-accessible, and with a permissive umask even writable, which lets
/// other local users enumerate it or plant the predictable temp and lock
/// names.
pub fn ensure_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    builder.mode(0o700);
    builder.create(path)
}

/// Writes `body` to `path` atomically and privately: a sibling tmp file with
/// mode `0600`, fsync, then rename. Shared by the home discovery cache and the
/// visit counters.
pub(crate) fn write_private(path: &Path, body: &[u8]) -> Result<()> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }

    // A pid-suffixed name built from the full file name plus `create_new`: a
    // crashed write can leave a leftover behind, and a planted file or symlink
    // (in a data directory someone else can write) must never be opened and
    // truncated. Building from the file name (not `with_extension`) keeps
    // `projects.json` and `projects.db` from ever mapping to one temp name.
    // `remove_file` unlinks the name itself, it does not follow a symlink.
    let mut name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(name);
    match std::fs::remove_file(&tmp) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Both files contain local paths; keep them private from the start.
        options.mode(0o600);
    }
    let mut file = options.open(&tmp)?;
    let write_and_rename = (|| -> io::Result<()> {
        file.write_all(body)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if let Err(err) = write_and_rename {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }

    // fsync the parent so the rename itself survives a crash, not just the
    // file contents; best effort, since the sync can fail on some filesystems.
    if let Some(parent) = path.parent()
        && let Ok(dir) = std::fs::File::open(parent)
    {
        let _ = dir.sync_all();
    }

    Ok(())
}

/// The legacy JSON index, the one-shot migration's source.
pub fn store_file(data_dir: &Path) -> PathBuf {
    data_dir.join("projects.json")
}

pub fn sqlite_file(data_dir: &Path) -> PathBuf {
    data_dir.join("projects.db")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_private_replaces_atomically_and_privately() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("store.json");
        std::fs::write(&path, "old").expect("seed");
        write_private(&path, b"new").expect("write");

        assert_eq!(std::fs::read_to_string(&path).expect("read"), "new");
        let entries: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert_eq!(entries.len(), 1, "no tmp litter survives: {entries:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "the file stays private");
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_private_does_not_follow_a_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "safe").expect("seed");
        let link = dir.path().join("store.json");
        std::os::unix::fs::symlink(&victim, &link).expect("symlink");

        write_private(&link, b"new").expect("write");

        assert_eq!(
            std::fs::read_to_string(&victim).expect("read"),
            "safe",
            "the link target is never written through"
        );
        assert_eq!(std::fs::read_to_string(&link).expect("read"), "new");
        assert!(
            !std::fs::symlink_metadata(&link)
                .expect("metadata")
                .is_symlink()
        );
    }

    #[test]
    fn read_rebuildable_json_refuses_links_and_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cache.json");
        std::fs::write(&path, "{\"dirs\":[]}").expect("seed");
        assert!(
            read_rebuildable_json::<serde_json::Value>(&path, 1024).is_some(),
            "a small regular file reads"
        );
        assert!(
            read_rebuildable_json::<serde_json::Value>(dir.path(), 1024).is_none(),
            "a directory is absent"
        );
        #[cfg(unix)]
        {
            let link = dir.path().join("cache-link.json");
            std::os::unix::fs::symlink(&path, &link).expect("symlink");
            assert!(
                read_rebuildable_json::<serde_json::Value>(&link, 1024).is_none(),
                "a symlink is absent"
            );

            // The whole point of `O_NONBLOCK | O_NOFOLLOW`: a FIFO must be
            // refused without blocking this thread forever.
            let fifo = dir.path().join("cache-fifo.json");
            make_fifo(&fifo);
            assert!(
                read_rebuildable_json::<serde_json::Value>(&fifo, 1024).is_none(),
                "a FIFO is absent, not a blocking read"
            );
        }

        std::fs::write(&path, "{\"dirs\":[]}").expect("grow past the cap");
        assert!(
            read_rebuildable_json::<serde_json::Value>(&path, 4).is_none(),
            "a file over the cap is absent"
        );
    }

    /// A plain `mkfifo(2)` on a fresh temp path.
    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let raw = CString::new(path.as_os_str().as_bytes()).expect("path");
        // SAFETY: the path is a fresh temp file name.
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0, "mkfifo");
    }

    #[cfg(unix)]
    #[test]
    fn open_follow_io_follows_symlinks_but_refuses_special_files() {
        let dir = tempfile::tempdir().expect("tempdir");

        // A symlinked small regular file is followed (dotfile managers do
        // this to `.git`/`include.path`); the type and size are still checked
        // on the followed target.
        let target = dir.path().join("target.json");
        std::fs::write(&target, b"ok").expect("target");
        let link = dir.path().join("target-link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        assert!(
            open_follow_io(&link, 1024).expect("open").is_some(),
            "a symlinked regular file is followed"
        );
        assert!(
            open_follow_io(&link, 1).expect("open").is_none(),
            "an over-cap followed target is refused"
        );

        let fifo = dir.path().join("follow-fifo");
        make_fifo(&fifo);
        let fifo_link = dir.path().join("follow-fifo-link");
        std::os::unix::fs::symlink(&fifo, &fifo_link).expect("symlink");
        assert!(
            open_follow_io(&fifo_link, 1024).expect("open").is_none(),
            "a symlink to a FIFO is not a regular file"
        );
        assert!(
            open_regular_io(&fifo, 1024).expect("open").is_none(),
            "the strict variant refuses a FIFO without blocking"
        );
    }

    #[test]
    fn absolute_overrides_win() {
        let dir = std::env::temp_dir().join("overdosecd-explicit");
        assert_eq!(
            resolve_data_dir(Some(&dir)).unwrap(),
            dir,
            "the --data-dir value should be used as-is"
        );
    }

    #[test]
    fn relative_overrides_are_refused() {
        let err = resolve_data_dir(Some(Path::new("relative/dir"))).expect_err("refused");
        assert!(matches!(err, Error::RelativePath { .. }), "{err:?}");
        assert_eq!(err.exit_code(), 1);
        // A relative `$OVERDOSECD_DATA_DIR` is the same hazard.
        let err = absolute("$OVERDOSECD_DATA_DIR", Path::new(".")).expect_err("refused");
        assert!(matches!(err, Error::RelativePath { .. }), "{err:?}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_store_files_are_refused() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().expect("tempdir");
        let real = temp.path().join("real.json");
        std::fs::write(&real, "{}").expect("write");
        let link = temp.path().join("projects.json");
        symlink(&real, &link).expect("symlink");

        let err = refuse_symlink(&link, "JSON index").expect_err("refused");
        assert!(matches!(err, Error::SymlinkedPath { .. }), "{err:?}");
        assert_eq!(err.exit_code(), 3);

        // A regular file and a missing file are both fine.
        assert!(refuse_symlink(&real, "JSON index").is_ok());
        assert!(refuse_symlink(&temp.path().join("absent"), "JSON index").is_ok());
    }

    #[test]
    fn sibling_backups_never_clobber() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("projects.json");

        let first = sibling_backup(&path, "corrupt");
        std::fs::write(&first, "first").expect("write backup");
        let second = sibling_backup(&path, "corrupt");
        assert_ne!(first, second, "a second event gets its own name");
        std::fs::write(&second, "second").expect("write backup");

        assert_eq!(std::fs::read_to_string(&first).unwrap(), "first");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "second");
        let name = second.file_name().unwrap().to_string_lossy();
        assert!(name.ends_with("-1"), "numeric suffix: {name}");
    }

    #[test]
    fn store_file_is_projects_json() {
        assert_eq!(
            store_file(Path::new("/data/overdosecd")),
            PathBuf::from("/data/overdosecd/projects.json")
        );
    }

    #[test]
    fn sqlite_file_is_projects_db() {
        assert_eq!(
            sqlite_file(Path::new("/data/overdosecd")),
            PathBuf::from("/data/overdosecd/projects.db")
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_dir_creates_private_directories() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let data = temp.path().join("nested").join("overdosecd");
        ensure_dir(&data).expect("create");
        let mode = |path: &Path| {
            std::fs::metadata(path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode(&data), 0o700, "the data directory is private");
        assert_eq!(mode(data.parent().unwrap()), 0o700, "parents too");

        ensure_dir(&data).expect("existing directories are accepted");
        assert_eq!(mode(&data), 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn open_lock_file_is_private_and_refuses_links_and_fifos() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let lock = dir.path().join("test.lock");
        let file = open_lock_file(&lock)
            .expect("open")
            .expect("regular lock file");
        let mode = file.metadata().expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "lock file is private");
        drop(file);

        // Pre-existing wide mode (e.g. from an older release) is tightened.
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        let file = open_lock_file(&lock)
            .expect("reopen")
            .expect("regular lock file");
        let mode = file.metadata().expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "existing wide lock file is tightened");
        drop(file);

        // Symlink is refused with ELOOP.
        let target = dir.path().join("real");
        std::fs::write(&target, b"").expect("target");
        let link = dir.path().join("link.lock");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let err = open_lock_file(&link).expect_err("symlink refused");
        assert_eq!(err.raw_os_error(), Some(libc::ELOOP));

        // FIFO never blocks: either ENXIO (no reader) or Ok(None) (not regular).
        let fifo = dir.path().join("fifo.lock");
        make_fifo(&fifo);
        match open_lock_file(&fifo) {
            Ok(None) => {}
            Err(err) if err.raw_os_error() == Some(libc::ENXIO) => {}
            other => panic!("expected FIFO refusal without blocking, got {other:?}"),
        }

        // Directory is refused (EISDIR or Ok(None)).
        let subdir = dir.path().join("dir.lock");
        std::fs::create_dir(&subdir).expect("mkdir");
        match open_lock_file(&subdir) {
            Ok(None) => {}
            Err(err) if err.raw_os_error() == Some(libc::EISDIR) => {}
            other => panic!("expected directory refusal, got {other:?}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn sibling_backup_skips_dangling_symlinks() {
        let dir = tempfile::tempdir().expect("tempdir");
        let base = dir.path().join("projects.json");
        let first = sibling_backup(&base, "corrupt");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &first).expect("dangling");
        let second = sibling_backup(&base, "corrupt");
        assert_ne!(first, second, "dangling symlink must not be clobbered");
    }

    #[test]
    fn write_private_cleans_up_temp_file_on_rename_failure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("occupied-dir");
        std::fs::create_dir(&target).expect("mkdir");
        std::fs::write(target.join("keep"), b"x").expect("seed");

        assert!(write_private(&target, b"body").is_err());
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .expect("read_dir")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp litter left behind: {leftovers:?}"
        );
    }
}
