use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::paths;
use crate::project::Project;
use crate::store::json::read_legacy;
use crate::store::sqlite::SqliteStore;

/// How long a concurrent migration waits for the migration lock.
const LOCK_TIMEOUT: Duration = Duration::from_millis(500);

/// What [`run`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The JSON index moved into the database; the original is kept as
    /// `backup`.
    Migrated { projects: usize, backup: PathBuf },

    /// A database was already present, with no JSON index left beside it.
    AlreadyMigrated { db: PathBuf },
}

/// Moves `projects.json` into `projects.db`.
///
/// The JSON original is renamed to `projects.json.migrated-<timestamp>` and
/// never deleted. Running twice is fine: the second run reports
/// [`Outcome::AlreadyMigrated`]. A database that already holds projects is
/// refused instead of overwritten; an empty one (schema only) is reused.
pub fn run(data_dir: &Path) -> Result<Outcome> {
    run_with(data_dir, &|db, projects| {
        SqliteStore::new(db).save(projects)
    })
}

/// The lock file that serializes concurrent migrations.
pub(crate) fn lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join("projects.json.migrate.lock")
}

/// Acquires an exclusive flock on `projects.json.migrate.lock` with a short
/// bounded retry so two processes starting together with a legacy
/// `projects.json` never race across the rename/marker window.
fn lock_migration(data_dir: &Path) -> Result<fs::File> {
    use std::os::unix::io::AsRawFd;

    paths::ensure_dir(data_dir)?;
    let path = lock_path(data_dir);
    paths::refuse_symlink(&path, "migration lock")?;
    let file = match paths::open_lock_file(&path) {
        Ok(Some(file)) => file,
        Ok(None) => {
            return Err(Error::Storage(format!(
                "{} is not a regular lock file",
                path.display()
            )));
        }
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(Error::SymlinkedPath {
                kind: "migration lock",
                path,
            });
        }
        Err(err) => return Err(err.into()),
    };
    let deadline = Instant::now() + LOCK_TIMEOUT;
    loop {
        // SAFETY: `flock` only inspects the descriptor, which `file` keeps
        // open for the life of the returned guard.
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(file);
        }
        let err = std::io::Error::last_os_error();
        if err.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        if err.kind() != std::io::ErrorKind::WouldBlock {
            return Err(err.into());
        }
        if Instant::now() >= deadline {
            return Err(Error::LockTimeout(path));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// [`run`] with an injectable save step, so a failed database write can be
/// exercised without a read-only filesystem.
fn run_with(data_dir: &Path, save: &dyn Fn(PathBuf, &[Project]) -> Result<()>) -> Result<Outcome> {
    let json_path = paths::store_file(data_dir);
    let db_path = paths::sqlite_file(data_dir);
    let marker = marker_path(data_dir);

    // Fast path: nothing legacy and no marker means nothing to lock or migrate.
    if fs::symlink_metadata(&json_path).is_err() && fs::symlink_metadata(&marker).is_err() {
        paths::refuse_symlink(&db_path, "SQLite database")?;
        if fs::symlink_metadata(&db_path).is_ok() {
            return Ok(Outcome::AlreadyMigrated { db: db_path });
        }
        return Err(Error::NothingToMigrate(json_path));
    }

    let _guard = lock_migration(data_dir)?;
    run_locked(data_dir, save)
}

/// Runs the migration while holding [`lock_migration`].
fn run_locked(
    data_dir: &Path,
    save: &dyn Fn(PathBuf, &[Project]) -> Result<()>,
) -> Result<Outcome> {
    let json_path = paths::store_file(data_dir);
    let db_path = paths::sqlite_file(data_dir);
    let marker = marker_path(data_dir);

    paths::refuse_symlink(&json_path, "legacy JSON index")?;
    paths::refuse_symlink(&db_path, "SQLite database")?;
    paths::refuse_symlink(&marker, "migration marker")?;

    let db_exists = fs::symlink_metadata(&db_path).is_ok();
    let json_exists = fs::symlink_metadata(&json_path).is_ok();
    // An interrupted migration leaves a marker and a `migrated-*` backup
    // with no live JSON and an empty (or missing) database. Report the
    // recovery instead of pretending an empty index was already migrated or
    // had nothing to migrate; a stale marker (populated database, or no
    // backup to recover from) is cleaned up by `resolve_marker`.
    if !json_exists
        && fs::symlink_metadata(&marker).is_ok()
        && let Some(backup) = resolve_marker(data_dir, &db_path)?
    {
        return Err(interrupted_error(&backup, &json_path));
    }
    if db_exists {
        if !json_exists {
            return Ok(Outcome::AlreadyMigrated { db: db_path });
        }
        if !SqliteStore::new(db_path.clone()).is_empty()? {
            return Err(Error::MigrationClash {
                json: json_path,
                db: db_path,
            });
        }
    } else if !json_exists {
        return Err(Error::NothingToMigrate(json_path));
    }

    let projects = read_legacy(&json_path)?;
    let count = projects.len();

    // Move the JSON aside *before* writing the database. The old order
    // populated the database first, so a failed rename left "populated DB +
    // live JSON" behind, which every later command reports as
    // `MigrationClash` — permanently. Now a failed save simply puts the JSON
    // back and the migration is retryable.
    //
    // The marker narrows what a crash can hide: it exists only while the JSON
    // is renamed aside and the database is not yet populated, so startup can
    // tell that state apart from a legitimately empty index.
    paths::write_private(&marker, b"migrating\n")?;

    let backup = paths::sibling_backup(&json_path, "migrated");
    if let Err(err) = fs::rename(&json_path, &backup) {
        let _ = fs::remove_file(&marker);
        return Err(err.into());
    }

    if let Err(err) = save(db_path, &projects) {
        // Best effort: restore the original name so the next run retries.
        // A failed restore is reported alongside the save error.
        if let Err(restore) = fs::rename(&backup, &json_path) {
            return Err(Error::Storage(format!(
                "{err}; the legacy index could not be moved back from {}: {restore}",
                backup.display()
            )));
        }
        let _ = fs::remove_file(&marker);
        return Err(err);
    }

    // The database is populated; the marker has served its purpose. A failed
    // removal is harmless: the recovery check only fires for an *empty* index.
    let _ = fs::remove_file(&marker);
    Ok(Outcome::Migrated {
        projects: count,
        backup,
    })
}

/// The transient marker written during `run`'s rename window.
fn marker_path(data_dir: &Path) -> PathBuf {
    data_dir.join("projects.json.migrating")
}

/// The startup one-shot: migrates a `projects.json` left by 0.2.0 before any
/// command touches the index. `None` when there is nothing to migrate.
///
/// A corrupt legacy file is quarantined by [`read_legacy`] and the error is
/// returned; a clash with a populated database is [`Error::MigrationClash`].
///
/// A crash while the migration marker exists leaves no live JSON and an empty
/// (or missing) database — which used to read as an empty index, silently.
/// That state is reported instead, so the backup is findable.
pub fn auto(data_dir: &Path) -> Result<Option<Outcome>> {
    let json = paths::store_file(data_dir);
    let marker = marker_path(data_dir);
    if fs::symlink_metadata(&json).is_err() && fs::symlink_metadata(&marker).is_err() {
        return Ok(None);
    }

    let _guard = lock_migration(data_dir)?;
    paths::refuse_symlink(&marker, "migration marker")?;
    if fs::symlink_metadata(&json).is_ok() {
        return run_locked(data_dir, &|db, projects| {
            SqliteStore::new(db).save(projects)
        })
        .map(Some);
    }
    if fs::symlink_metadata(&marker).is_ok() {
        let db = paths::sqlite_file(data_dir);
        if let Some(backup) = resolve_marker(data_dir, &db)? {
            return Err(interrupted_error(&backup, &json));
        }
    }
    Ok(None)
}

/// Decides what a leftover `projects.json.migrating` marker means.
///
/// Returns the `migrated-*` backup to restore when the index is empty (an
/// interrupted migration); otherwise the marker is stale and is removed:
/// either the database already holds projects (the migration landed and only
/// the marker removal failed) or there is no backup to recover from.
///
/// Real database errors (a lock timeout, a symlinked database) propagate
/// instead of being mistaken for an empty index.
fn resolve_marker(data_dir: &Path, db: &Path) -> Result<Option<PathBuf>> {
    let marker = marker_path(data_dir);
    let Some(backup) = interrupted_backup(data_dir)? else {
        let _ = fs::remove_file(&marker);
        return Ok(None);
    };
    let empty =
        fs::symlink_metadata(db).is_err() || SqliteStore::new(db.to_path_buf()).is_empty()?;
    if empty {
        return Ok(Some(backup));
    }
    let _ = fs::remove_file(&marker);
    Ok(None)
}

/// The recovery message for an interrupted migration.
fn interrupted_error(backup: &Path, json: &Path) -> Error {
    Error::Storage(format!(
        "an interrupted migration left no index; {} holds a migrated copy — rename it back to {} to recover (or remove it to start empty)",
        backup.display(),
        json.display()
    ))
}

/// The newest `projects.json.migrated-*` sibling, if one exists.
///
/// A directory read or metadata failure propagates (a missing directory means
/// "no backup"); it must not be confused with "no backup exists", or
/// `resolve_marker` would delete the only recovery pointer during a
/// transient error.
fn interrupted_backup(data_dir: &Path) -> Result<Option<PathBuf>> {
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    let entries = match fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("projects.json.migrated-") {
            continue;
        }
        // Do not follow symlinks when scanning for recovery backups.
        if !entry.file_type()?.is_file() {
            continue;
        }
        let modified = entry.metadata()?.modified()?;
        if newest.as_ref().is_none_or(|(when, _)| modified > *when) {
            newest = Some((modified, entry.path()));
        }
    }
    Ok(newest.map(|(_, path)| path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Project;
    use crate::store::json::StoreFile;

    fn directory() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn project(name: &str) -> Project {
        Project::for_test(name, &format!("/tmp/{name}"))
    }

    fn write_json(dir: &Path, projects: &[Project]) {
        let body =
            serde_json::to_string_pretty(&StoreFile::new(projects.to_vec())).expect("encode index");
        crate::paths::write_private(&paths::store_file(dir), body.as_bytes()).expect("write json");
    }

    #[test]
    fn auto_does_nothing_without_a_legacy_index() {
        let dir = directory();
        assert!(
            auto(dir.path()).expect("auto is quiet").is_none(),
            "no json, no migration"
        );
    }

    #[test]
    fn an_interrupted_migration_is_reported_instead_of_silently_empty() {
        let dir = directory();
        let backup = paths::sibling_backup(&paths::store_file(dir.path()), "migrated");
        fs::write(&backup, "[]").expect("write backup");
        // The crash state: the marker exists, the JSON was moved aside, and
        // the database is absent (or schema-only).
        fs::write(marker_path(dir.path()), b"migrating\n").expect("write marker");
        SqliteStore::new(paths::sqlite_file(dir.path()))
            .save(&[])
            .expect("schema-only database");

        let err = auto(dir.path()).expect_err("an interrupted migration is loud");
        let rendered = err.to_string();
        assert!(
            rendered.contains(&backup.display().to_string()),
            "the message must name the backup to restore: {rendered}"
        );
        assert!(
            rendered.contains("interrupted"),
            "the message must say what happened: {rendered}"
        );

        // Without the marker it is just a (legitimately) empty index.
        fs::remove_file(marker_path(dir.path())).expect("remove marker");
        assert!(
            auto(dir.path()).expect("quiet again").is_none(),
            "an empty index with an old backup is not an interrupted migration"
        );
    }

    #[test]
    fn a_successful_migration_clears_the_marker() {
        let dir = directory();
        write_json(dir.path(), &[project("alpha")]);
        run(dir.path()).expect("migrate");
        assert!(
            !marker_path(dir.path()).exists(),
            "the transient marker must not survive a successful migration"
        );
        assert!(auto(dir.path()).expect("quiet").is_none());
    }

    #[test]
    fn auto_migrates_a_legacy_index_once() {
        let dir = directory();
        write_json(dir.path(), &[project("alpha"), project("beta")]);

        let outcome = auto(dir.path())
            .expect("auto migrates")
            .expect("an outcome");
        assert!(matches!(outcome, Outcome::Migrated { projects: 2, .. }));
        assert!(
            !paths::store_file(dir.path()).exists(),
            "the live json moves aside"
        );
        assert!(
            auto(dir.path()).expect("second run").is_none(),
            "the second run has nothing to do"
        );
        let loaded = SqliteStore::new(paths::sqlite_file(dir.path()))
            .load()
            .expect("load migrated database");
        assert_eq!(loaded.len(), 2);
    }

    #[test]
    fn migrates_projects_and_keeps_the_original() {
        let dir = directory();
        write_json(dir.path(), &[project("alpha"), project("beta")]);

        let outcome = run(dir.path()).expect("migrate");
        let Outcome::Migrated { projects, backup } = outcome else {
            panic!("expected a migration");
        };
        assert_eq!(projects, 2);
        assert!(backup.exists(), "the original must be kept");
        assert!(
            !paths::store_file(dir.path()).exists(),
            "the live json must move aside"
        );

        let loaded = SqliteStore::new(paths::sqlite_file(dir.path()))
            .load()
            .expect("load migrated database");
        assert_eq!(loaded.len(), 2);
    }

    #[test]
    fn running_twice_reports_already_migrated() {
        let dir = directory();
        write_json(dir.path(), &[project("alpha")]);
        run(dir.path()).expect("first migrate");

        let outcome = run(dir.path()).expect("second migrate");
        assert!(matches!(outcome, Outcome::AlreadyMigrated { .. }));
    }

    #[test]
    fn refuses_to_overwrite_a_database_with_projects() {
        let dir = directory();
        write_json(dir.path(), &[project("alpha")]);
        run(dir.path()).expect("first migrate");

        // A new JSON index appears while the database holds data.
        write_json(dir.path(), &[project("beta")]);
        let err = run(dir.path()).unwrap_err();
        assert!(
            matches!(err, Error::MigrationClash { .. }),
            "error was: {err:?}"
        );
        assert!(
            paths::store_file(dir.path()).exists(),
            "a refused migration must leave the json in place"
        );
    }

    #[test]
    fn nothing_to_migrate_is_an_error() {
        let dir = directory();
        let err = run(dir.path()).unwrap_err();
        assert!(matches!(err, Error::NothingToMigrate(_)));
    }

    #[test]
    fn a_failed_save_restores_the_json_and_stays_retryable() {
        let dir = directory();
        write_json(dir.path(), &[project("alpha")]);

        let err = run_with(dir.path(), &|_db, _projects| {
            Err(Error::Storage("simulated write failure".to_owned()))
        })
        .expect_err("the save fails");
        assert!(err.to_string().contains("simulated"), "error was: {err}");
        assert!(
            paths::store_file(dir.path()).exists(),
            "the legacy index must be back in place, not renamed aside"
        );
        // A real `save` may have created the schema before its transaction
        // fails; what matters is that no project data landed.
        assert!(
            SqliteStore::new(paths::sqlite_file(dir.path()))
                .is_empty()
                .unwrap_or(true),
            "the failed save must not leave a populated database"
        );

        // The next run (with a working save) goes through.
        let outcome = run(dir.path()).expect("retry succeeds");
        assert!(matches!(outcome, Outcome::Migrated { projects: 1, .. }));
    }

    #[test]
    fn an_empty_database_is_reused() {
        let dir = directory();
        SqliteStore::new(paths::sqlite_file(dir.path()))
            .save(&[])
            .expect("create empty database");
        write_json(dir.path(), &[project("alpha")]);

        let outcome = run(dir.path()).expect("migrate into the empty database");
        assert!(
            matches!(outcome, Outcome::Migrated { projects: 1, .. }),
            "expected a one-project migration, got {outcome:?}"
        );
    }

    #[test]
    fn backups_never_overwrite_each_other() {
        let dir = directory();
        write_json(dir.path(), &[project("alpha")]);
        let Outcome::Migrated { backup: first, .. } = run(dir.path()).unwrap() else {
            panic!("expected the first migration");
        };

        // Empty the database again so a second migration is allowed.
        SqliteStore::new(paths::sqlite_file(dir.path()))
            .save(&[])
            .expect("empty the database");
        write_json(dir.path(), &[project("beta")]);
        let Outcome::Migrated { backup: second, .. } = run(dir.path()).unwrap() else {
            panic!("expected the second migration");
        };

        assert_ne!(first, second, "backup names must not collide");
        assert!(first.exists() && second.exists());
    }

    #[test]
    fn concurrent_auto_migrations_do_not_race() {
        let dir = directory();
        write_json(dir.path(), &[project("alpha"), project("beta")]);
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let path = dir.path().to_path_buf();
                std::thread::spawn(move || auto(&path))
            })
            .collect();
        let mut migrated = 0;
        for handle in handles {
            match handle.join().expect("thread").expect("no race error") {
                Some(Outcome::Migrated { projects: 2, .. }) => migrated += 1,
                None => {}
                other => panic!("unexpected outcome: {other:?}"),
            }
        }
        assert_eq!(migrated, 1, "exactly one thread runs the migration");
        assert_eq!(
            SqliteStore::new(paths::sqlite_file(dir.path()))
                .load()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn duplicate_ids_in_the_legacy_index_restore_the_json_and_fail() {
        let dir = directory();
        let first = project("alpha");
        let mut duplicate = first.clone();
        duplicate.path = PathBuf::from("/tmp/alpha-2");
        write_json(dir.path(), &[first, duplicate]);

        let err = run(dir.path()).expect_err("duplicate ids must fail");
        assert!(err.to_string().contains("duplicate project id"), "{err}");
        assert!(
            paths::store_file(dir.path()).exists(),
            "the legacy index must be restored for a retry"
        );
        assert!(
            !paths::sqlite_file(dir.path()).exists(),
            "no populated database may be left behind"
        );
        assert!(
            !marker_path(dir.path()).exists(),
            "the marker must be removed on failure"
        );
    }

    #[test]
    fn a_stale_marker_beside_a_populated_database_is_cleaned_up() {
        let dir = directory();
        write_json(dir.path(), &[project("alpha")]);
        run(dir.path()).expect("migrate");
        // Crash between the populated save and the marker removal.
        fs::write(marker_path(dir.path()), b"migrating\n").expect("stale marker");

        assert!(
            auto(dir.path()).expect("auto is quiet").is_none(),
            "a populated database is not an interrupted migration"
        );
        assert!(
            !marker_path(dir.path()).exists(),
            "the stale marker must be removed"
        );
    }

    #[test]
    fn a_marker_with_no_backup_is_cleaned_up() {
        let dir = directory();
        fs::write(marker_path(dir.path()), b"migrating\n").expect("stale marker");
        assert!(auto(dir.path()).expect("auto is quiet").is_none());
        assert!(!marker_path(dir.path()).exists());
    }

    #[test]
    fn manual_migrate_reports_an_interrupted_migration_instead_of_already_migrated() {
        let dir = directory();
        let backup = paths::sibling_backup(&paths::store_file(dir.path()), "migrated");
        fs::write(&backup, "[]").expect("write backup");
        fs::write(marker_path(dir.path()), b"migrating\n").expect("marker");
        SqliteStore::new(paths::sqlite_file(dir.path()))
            .save(&[])
            .expect("schema-only database");

        for err in [
            run(dir.path()).expect_err("manual run reports recovery"),
            auto(dir.path()).expect_err("auto reports recovery"),
        ] {
            let rendered = err.to_string();
            assert!(rendered.contains("interrupted"), "{rendered}");
            assert!(
                rendered.contains(&backup.display().to_string()),
                "{rendered}"
            );
        }
        assert!(
            marker_path(dir.path()).exists(),
            "the recovery marker stays until the user restores or removes the backup"
        );
    }

    #[cfg(unix)]
    #[test]
    fn migration_refuses_dangling_json_and_marker_symlinks_and_writes_private_marker() {
        use std::os::unix::fs::PermissionsExt;

        let dir = directory();
        std::os::unix::fs::symlink(dir.path().join("missing"), paths::store_file(dir.path()))
            .expect("dangling json symlink");
        assert!(matches!(
            auto(dir.path()).unwrap_err(),
            Error::SymlinkedPath { .. }
        ));
        assert!(matches!(
            run(dir.path()).unwrap_err(),
            Error::SymlinkedPath { .. }
        ));

        let dir2 = directory();
        write_json(dir2.path(), &[project("alpha")]);
        std::os::unix::fs::symlink(dir2.path().join("real"), marker_path(dir2.path()))
            .expect("marker symlink");
        assert!(matches!(
            run(dir2.path()).unwrap_err(),
            Error::SymlinkedPath { .. }
        ));

        // Marker is created mode 0600 during migration.
        let dir3 = directory();
        write_json(dir3.path(), &[project("alpha")]);
        let marker = marker_path(dir3.path());
        run_with(dir3.path(), &|db, projects| {
            let mode = fs::symlink_metadata(&marker)
                .expect("marker present")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "marker must be mode 0600");
            SqliteStore::new(db).save(projects)
        })
        .expect("migrate");

        // Symlinked backup is ignored by interrupted_backup.
        let dir4 = directory();
        let target = dir4.path().join("other");
        fs::write(&target, "[]").unwrap();
        let backup = paths::sibling_backup(&paths::store_file(dir4.path()), "migrated");
        std::os::unix::fs::symlink(&target, &backup).unwrap();
        assert_eq!(interrupted_backup(dir4.path()).expect("scan"), None);
    }
}
