use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior};

use crate::error::{Error, Result};
use crate::project::{GitInfo, Kind, Project};

const CURRENT_VERSION: u32 = 3;

/// How long a writer waits for the database lock before giving up (the
/// pre-SQLite JSON backend waited the same for its sidecar lock).
const BUSY_TIMEOUT: Duration = Duration::from_millis(500);

/// Jumps kept per project in the `usage` log; the oldest rows are pruned with
/// each new jump, so the log stays bounded.
const USAGE_KEEP: usize = 500;

/// Per-process monotonic counter so two threads migrating the same database
/// in the same second never pick the same backup filename.
static BACKUP_COUNTER: AtomicU64 = AtomicU64::new(0);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS projects (
    id              TEXT PRIMARY KEY,
    name            TEXT NOT NULL,
    path            TEXT NOT NULL UNIQUE,
    aliases         TEXT NOT NULL DEFAULT '[]',
    tags            TEXT NOT NULL DEFAULT '[]',
    created_at      TEXT NOT NULL,
    last_used_at    TEXT,
    use_count       INTEGER NOT NULL DEFAULT 0,
    pinned          INTEGER NOT NULL DEFAULT 0,
    git             INTEGER NOT NULL DEFAULT 0,
    git_remote_name TEXT,
    git_remote_url  TEXT,
    kind            TEXT,
    env             TEXT,
    enter_cmd       TEXT
) STRICT;
CREATE TABLE IF NOT EXISTS usage (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    used_at    TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS usage_project_time ON usage(project_id, used_at);
CREATE TABLE IF NOT EXISTS notes (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL,
    text       TEXT NOT NULL,
    PRIMARY KEY (project_id, seq)
) STRICT;
";

const SELECT_PROJECTS_BASE: &str = "
SELECT id, name, path, aliases, tags, created_at, last_used_at, use_count,
       pinned, git, git_remote_name, git_remote_url, kind
FROM projects
ORDER BY rowid
";

/// The full row, including the profile columns; `SELECT_PROJECTS_BASE` plus
/// them, so a query path that does not need profiles uses the shorter one.
const SELECT_PROJECTS: &str = "
SELECT id, name, path, aliases, tags, created_at, last_used_at, use_count,
       pinned, git, git_remote_name, git_remote_url, kind, env, enter_cmd
FROM projects
ORDER BY rowid
";

/// Upserts instead of `INSERT OR REPLACE` so a rewritten row keeps its
/// `usage` history (replace would delete and re-insert, cascading the log).
/// Used for both fresh inserts and rewrites: `ON CONFLICT` cannot fire on a
/// row that is not there yet.
const UPSERT_PROJECT: &str = "
INSERT INTO projects (
    id, name, path, aliases, tags, created_at, last_used_at, use_count,
    pinned, git, git_remote_name, git_remote_url, kind, env, enter_cmd
) VALUES (
    :id, :name, :path, :aliases, :tags, :created_at, :last_used_at,
    :use_count, :pinned, :git, :git_remote_name, :git_remote_url, :kind,
    :env, :enter_cmd
)
ON CONFLICT(id) DO UPDATE SET
    name = excluded.name,
    path = excluded.path,
    aliases = excluded.aliases,
    tags = excluded.tags,
    created_at = excluded.created_at,
    last_used_at = excluded.last_used_at,
    use_count = excluded.use_count,
    pinned = excluded.pinned,
    git = excluded.git,
    git_remote_name = excluded.git_remote_name,
    git_remote_url = excluded.git_remote_url,
    kind = excluded.kind,
    env = excluded.env,
    enter_cmd = excluded.enter_cmd
";

/// SQLite storage: WAL journal, one transaction per mutation.
///
/// `update` diffs the in-memory snapshot against the closure's result and
/// writes only the rows that changed, so a tracked jump costs one row update
/// instead of a whole-index rewrite. A missing database reads as an empty
/// index; the file is created with mode `0600` on Unix.
pub struct SqliteStore {
    path: PathBuf,
}

impl SqliteStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Refuses a symbolic link or any other non-regular file on the database
    /// itself or any of its SQLite sidecars (`-wal`, `-shm`, `-journal`),
    /// which SQLite opens directly. A FIFO there would block every command.
    fn refuse_db_files(&self) -> Result<()> {
        crate::paths::refuse_non_regular(&self.path, "SQLite database")?;
        for (sidecar, kind) in crate::paths::sqlite_sidecars(&self.path) {
            crate::paths::refuse_non_regular(&sidecar, kind)?;
        }
        Ok(())
    }

    /// The database path with its parent directory canonicalized, so only the
    /// final component can be a link — which `SQLITE_OPEN_NOFOLLOW` refuses
    /// even if it was swapped in after [`refuse_db_files`](Self::refuse_db_files).
    fn resolved_path(&self) -> Result<PathBuf> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            crate::paths::ensure_dir(parent)?;
            let canonical = parent.canonicalize()?;
            if let Some(name) = self.path.file_name() {
                return Ok(canonical.join(name));
            }
        }
        Ok(self.path.clone())
    }

    /// Reads the project set without creating the schema or taking the write
    /// lock; tests use this to pin that a read-only open reports an old
    /// schema instead of migrating it.
    #[cfg(test)]
    pub fn load_readonly(&self) -> Result<Vec<Project>> {
        self.refuse_db_files()?;
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let path = self.resolved_path()?;
        let flags =
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let conn =
            Connection::open_with_flags(&path, flags).map_err(|err| self.map_rusqlite(err))?;
        let version = self.read_schema_version(&conn)?;
        if version < CURRENT_VERSION {
            return Err(self.storage_err(format!(
                "schema version {version} is older than this build ({CURRENT_VERSION}); a write command migrates it"
            )));
        }
        self.load_projects(&conn)
    }

    /// [`update`](Store::update) with a custom lock wait; used by tests.
    pub(crate) fn update_with_timeout<R>(
        &self,
        timeout: Duration,
        f: impl FnOnce(&mut Vec<Project>) -> Result<R>,
    ) -> Result<R> {
        let mut conn = self.open_with_timeout(timeout)?;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| self.map_rusqlite(err))?;

        let before = self.load_projects(&transaction)?;
        // Fingerprints instead of a deep clone of the whole index: the clone
        // duplicated every string, vector, and note just to answer "did this
        // row change?" one statement later.
        let baseline: HashMap<String, RowState> = before
            .iter()
            .map(|project| {
                (
                    project.id.clone(),
                    RowState {
                        row: project_fingerprint(project),
                        notes: notes_fingerprint(project),
                    },
                )
            })
            .collect();
        let mut after = before;
        let output = f(&mut after)?;
        self.apply_diff(&transaction, &baseline, &after)?;

        transaction.commit().map_err(|err| self.map_rusqlite(err))?;
        Ok(output)
    }

    /// Writes the whole snapshot in one transaction. Production callers go
    /// through [`Store::update`], which diffs; the migration and tests use
    /// this directly.
    pub(crate) fn save(&self, projects: &[Project]) -> Result<()> {
        // `INSERT OR IGNORE INTO keep_ids` plus `ON CONFLICT(id) DO UPDATE`
        // would silently collapse two rows with the same id into one while
        // the migration still reported both. Refuse the whole save instead;
        // the caller restores `projects.json` on the error.
        let mut seen_ids: HashSet<&str> = HashSet::with_capacity(projects.len());
        for project in projects {
            if !seen_ids.insert(project.id.as_str()) {
                return Err(self.storage_err(format!(
                    "duplicate project id `{}` in the legacy index",
                    crate::sanitize::text(&project.id)
                )));
            }
        }
        let mut conn = self.open()?;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| self.map_rusqlite(err))?;

        // A temp table survives any project count without a huge `IN (...)`.
        transaction
            .execute_batch(
                "CREATE TEMP TABLE IF NOT EXISTS keep_ids (id TEXT PRIMARY KEY);\n\
                 DELETE FROM keep_ids;",
            )
            .map_err(|err| self.map_rusqlite(err))?;
        {
            let mut keep = transaction
                .prepare("INSERT OR IGNORE INTO keep_ids (id) VALUES (?1)")
                .map_err(|err| self.map_rusqlite(err))?;
            for project in projects {
                keep.execute([&project.id])
                    .map_err(|err| self.map_rusqlite(err))?;
            }
        }
        transaction
            .execute(
                "DELETE FROM projects WHERE id NOT IN (SELECT id FROM keep_ids)",
                [],
            )
            .map_err(|err| self.map_rusqlite(err))?;

        let refs: Vec<&Project> = projects.iter().collect();
        self.park_colliding_paths(&transaction, &refs)?;

        {
            let mut upsert = transaction
                .prepare(UPSERT_PROJECT)
                .map_err(|err| self.map_rusqlite(err))?;
            for project in projects {
                self.execute_project(&mut upsert, project)?;
            }
        }
        // `save` is a whole-index write: every project's notes are rewritten.
        for project in projects {
            write_notes(&transaction, project).map_err(|err| self.map_rusqlite(err))?;
        }

        transaction.commit().map_err(|err| self.map_rusqlite(err))?;
        Ok(())
    }

    fn open(&self) -> Result<Connection> {
        self.open_with_timeout(BUSY_TIMEOUT)
    }

    fn open_with_timeout(&self, timeout: Duration) -> Result<Connection> {
        let path = self.resolved_path()?;
        self.refuse_db_files()?;
        create_private_file(&path)?;

        // `SQLITE_OPEN_NOFOLLOW` closes the check-then-open symlink race on
        // the final component; the parent was canonicalized above.
        let flags = rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let mut conn =
            Connection::open_with_flags(&path, flags).map_err(|err| self.map_rusqlite(err))?;
        conn.busy_timeout(timeout)
            .map_err(|err| self.map_rusqlite(err))?;
        // Foreign keys are per-connection; the cascade from `projects` to
        // `usage` depends on it.
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|err| self.map_rusqlite(err))?;
        // Persistent once set; skip the write-privileged path when it is
        // already WAL so reads stay unblocked by other writers.
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .map_err(|err| self.map_rusqlite(err))?;
        if !mode.eq_ignore_ascii_case("wal") {
            let _mode: String = conn
                .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
                .map_err(|err| self.map_rusqlite(err))?;
        }

        self.ensure_schema(&mut conn)?;
        Ok(conn)
    }

    fn ensure_schema(&self, conn: &mut Connection) -> Result<()> {
        // Stay read-only when the schema already exists: running the DDL
        // (or the seed insert) on every open would take the write lock and
        // block readers behind another process's transaction.
        let has_meta: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'meta'",
                [],
                |row| row.get(0),
            )
            .map_err(|err| self.map_rusqlite(err))?;
        if has_meta == 0 {
            // `BEGIN IMMEDIATE` under the busy wait: two processes racing on
            // a fresh database both saw "no meta" and the loser of the race
            // then failed on the duplicate DDL inside a deferred transaction.
            conn.execute_batch(&format!(
                "BEGIN IMMEDIATE;\n{SCHEMA}\nINSERT OR IGNORE INTO meta (key, value) \
                 VALUES ('schema_version', '{CURRENT_VERSION}');\nCOMMIT;"
            ))
            .map_err(|err| self.map_rusqlite(err))?;
        }

        let version = self.read_schema_version(conn)?;
        if version > CURRENT_VERSION {
            return Err(self.storage_err(format!(
                "written by a newer version of overdosecd (schema version {version}, this build supports {CURRENT_VERSION})"
            )));
        }
        if version < CURRENT_VERSION {
            self.migrate_schema(conn, version)?;
        }
        Ok(())
    }

    /// Migrates an older schema in place, after keeping a copy of the file as
    /// it was. Only a writable open calls this; `load_readonly` reports an old
    /// version instead of migrating.
    fn migrate_schema(&self, conn: &mut Connection, from: u32) -> Result<()> {
        if !matches!(from, 1 | 2) {
            return Err(self.storage_err(format!("unsupported schema version {from}")));
        }
        // `VACUUM INTO` writes a consistent copy, WAL content included.
        let backup = self.consistent_copy(conn, from)?;
        // The copy holds every indexed path; keep it as private as the
        // database (SQLite creates it with the umask). Tighten through an
        // `O_NOFOLLOW` handle (`fchmod`), so a symlink swapped in at the
        // backup name cannot redirect the chmod into someone else's file.
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            // The copy is forensic material; a readable-by-others backup is
            // not acceptable. A filesystem that refuses chmod must not leave
            // the copy behind while the migration aborts (it would be
            // recreated on every later open): remove it, then report.
            let tighten = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(&backup)
                .and_then(|file| {
                    if !file.metadata()?.is_file() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "backup is not a regular file",
                        ));
                    }
                    file.set_permissions(std::fs::Permissions::from_mode(0o600))
                });
            if let Err(err) = tighten {
                let cleanup = match std::fs::remove_file(&backup) {
                    Ok(()) => "removed it".to_owned(),
                    Err(remove) => format!("and removing it also failed: {remove}"),
                };
                return Err(self.storage_err(format!(
                    "could not restrict the migration backup {} ({cleanup}): {err}",
                    backup.display()
                )));
            }
        }

        // The write lock serializes concurrent first opens (the `ocd`
        // wrapper and the cd hook can race after an upgrade); the
        // version is re-read under it, so the loser of the race skips
        // the ALTERs instead of failing on a duplicate column. Its
        // backup above may then hold the already-migrated database —
        // redundant, never wrong.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| self.map_rusqlite(err))?;
        // A newer binary may have upgraded the database before this
        // transaction got the lock: refuse unknown/newer versions instead of
        // silently touching a schema this build does not know.
        let current = self.read_schema_version(&tx)?;
        if current > CURRENT_VERSION {
            return Err(self.storage_err(format!(
                "written by a newer version of overdosecd (schema version {current}, this build supports {CURRENT_VERSION})"
            )));
        }
        if current != CURRENT_VERSION && !matches!(current, 1 | 2) {
            return Err(self.storage_err(format!("unsupported schema version {current}")));
        }
        if current == 1 {
            // v0.1.0's schema, without the column.
            tx.execute_batch("ALTER TABLE projects ADD COLUMN kind TEXT;")
                .map_err(|err| self.map_rusqlite(err))?;
        }
        if current <= 2 {
            // v0.2.0's schema, without the notes table or the profile
            // and note columns. `SCHEMA` is all `IF NOT EXISTS`, so
            // running it here only adds the notes table.
            tx.execute_batch(
                "ALTER TABLE projects ADD COLUMN env TEXT;\n\
                 ALTER TABLE projects ADD COLUMN enter_cmd TEXT;",
            )
            .map_err(|err| self.map_rusqlite(err))?;
            tx.execute_batch(SCHEMA)
                .map_err(|err| self.map_rusqlite(err))?;
        }
        if current < CURRENT_VERSION {
            tx.execute_batch(&format!(
                "UPDATE meta SET value = '{CURRENT_VERSION}' \
                 WHERE key = 'schema_version';"
            ))
            .map_err(|err| self.map_rusqlite(err))?;
        }
        tx.commit().map_err(|err| self.map_rusqlite(err))
    }

    /// `VACUUM INTO` a fresh sibling copy of the database.
    ///
    /// The name carries this process's pid: two first opens (the `ocd` wrapper
    /// racing the cd hook) can never suggest the same target, so a failed
    /// `VACUUM` is the real error and the partial file it may have started is
    /// provably ours to remove.
    fn consistent_copy(&self, conn: &Connection, from: u32) -> Result<PathBuf> {
        let stamp = chrono::Utc::now().format("%Y%m%d%H%M%S");
        let name = self
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "projects.db".to_owned());
        for _ in 0..8 {
            // The atomic counter keeps two threads (or a recycled pid) in the
            // same second from choosing the same backup filename.
            let counter = BACKUP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let backup = self.path.with_file_name(format!(
                "{name}.v{from}-{stamp}-{pid}-{counter}",
                pid = std::process::id()
            ));
            if fs::symlink_metadata(&backup).is_ok() {
                // A leftover from a crashed earlier run or another writer.
                continue;
            }
            let Some(target) = backup.to_str() else {
                return Err(
                    self.storage_err("cannot back up the database to a non-UTF-8 path".to_owned())
                );
            };
            match conn.execute("VACUUM INTO ?1", [target]) {
                Ok(_) => return Ok(backup),
                Err(err) => {
                    // Another writer (outside this process) won the name: it
                    // is not ours, so do not unlink it — pick the next name.
                    if err.to_string().contains("already exists") {
                        continue;
                    }
                    // A failed VACUUM (disk full, unsupported) may have left a
                    // partial file; it is not a usable forensic copy.
                    let _ = std::fs::remove_file(&backup);
                    return Err(self.map_rusqlite(err));
                }
            }
        }
        Err(self.storage_err("could not find a free backup name".to_owned()))
    }

    /// The stored schema version, parsed; an unparsable value is a storage
    /// error rather than a silent fallback.
    fn read_schema_version(&self, conn: &Connection) -> Result<u32> {
        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get(0),
            )
            .map_err(|err| self.map_rusqlite(err))?;
        version
            .parse()
            .map_err(|_| self.storage_err(format!("unreadable schema version `{version}`")))
    }

    fn load_projects(&self, conn: &Connection) -> Result<Vec<Project>> {
        let mut statement = conn
            .prepare(SELECT_PROJECTS)
            .map_err(|err| self.map_rusqlite(err))?;
        let rows = statement
            .query_map([], row_to_project)
            .map_err(|err| self.map_rusqlite(err))?;

        let mut projects = Vec::new();
        for row in rows {
            projects.push(row.map_err(|err| self.map_rusqlite(err))?);
        }

        // The notes ride along in one ordered query; projects without rows
        // keep their empty list.
        if !notes_are_empty(conn).map_err(|err| self.map_rusqlite(err))? {
            let mut statement = conn
                .prepare("SELECT project_id, text FROM notes ORDER BY project_id, seq")
                .map_err(|err| self.map_rusqlite(err))?;
            let rows = statement
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|err| self.map_rusqlite(err))?;
            let mut notes: HashMap<String, Vec<String>> = HashMap::new();
            for row in rows {
                let (id, text) = row.map_err(|err| self.map_rusqlite(err))?;
                notes.entry(id).or_default().push(text);
            }
            for project in &mut projects {
                if let Some(list) = notes.remove(&project.id) {
                    project.notes = list;
                }
            }
        }

        Ok(projects)
    }

    /// [`load_projects`](Self::load_projects) without the profile columns and
    /// the notes query: `goto`, `complete`, and `list` never read them, and
    /// the two extra column decodes per row measurably cost at 100k.
    fn load_projects_lean(&self, conn: &Connection) -> Result<Vec<Project>> {
        let mut statement = conn
            .prepare(SELECT_PROJECTS_BASE)
            .map_err(|err| self.map_rusqlite(err))?;
        let rows = statement
            .query_map([], row_to_project_base)
            .map_err(|err| self.map_rusqlite(err))?;

        let mut projects = Vec::new();
        for row in rows {
            projects.push(row.map_err(|err| self.map_rusqlite(err))?);
        }
        Ok(projects)
    }

    /// Parks any surviving row whose current path is claimed as the new path
    /// of another row in `targets`, avoiding transient `UNIQUE(projects.path)`
    /// failures on swaps (`a <-> b`) and chains (`a -> b -> c`).
    ///
    /// Sentinel paths carry a leading NUL (illegal in Unix paths) plus the
    /// row's primary-key `id`, so they are unique and cannot collide with real
    /// entries.
    fn park_colliding_paths(&self, conn: &Connection, targets: &[&Project]) -> Result<()> {
        if targets.len() < 2 {
            return Ok(());
        }
        let has_rows: i64 = conn
            .query_row("SELECT EXISTS (SELECT 1 FROM projects)", [], |row| {
                row.get(0)
            })
            .map_err(|err| self.map_rusqlite(err))?;
        if has_rows == 0 {
            return Ok(());
        }

        let upsert_ids: HashSet<&str> = targets.iter().map(|project| project.id.as_str()).collect();
        let mut find_holder = conn
            .prepare("SELECT id FROM projects WHERE path = ?1")
            .map_err(|err| self.map_rusqlite(err))?;
        let mut to_park: HashSet<String> = HashSet::new();
        for project in targets {
            let path = project
                .path
                .to_str()
                .ok_or_else(|| Error::NonUtf8Path(project.path.clone()))?;
            let holder: Option<String> = find_holder
                .query_row([path], |row| row.get(0))
                .optional()
                .map_err(|err| self.map_rusqlite(err))?;
            if let Some(holder) = holder
                && holder != project.id
                && upsert_ids.contains(holder.as_str())
            {
                to_park.insert(holder);
            }
        }
        drop(find_holder);

        if !to_park.is_empty() {
            let mut park = conn
                .prepare("UPDATE projects SET path = ?1 WHERE id = ?2")
                .map_err(|err| self.map_rusqlite(err))?;
            for holder in &to_park {
                let sentinel = format!("\0reloc-{holder}");
                park.execute(rusqlite::params![&sentinel, holder])
                    .map_err(|err| self.map_rusqlite(err))?;
            }
        }
        Ok(())
    }

    /// Writes the difference between the fingerprint baseline and `after`.
    /// Unchanged rows are left alone, and removed rows cascade their `usage`
    /// entries away.
    fn apply_diff(
        &self,
        conn: &Connection,
        before: &HashMap<String, RowState>,
        after: &[Project],
    ) -> Result<()> {
        let after_ids: HashSet<&str> = after.iter().map(|project| project.id.as_str()).collect();

        for stale in before.keys().filter(|id| !after_ids.contains(id.as_str())) {
            conn.execute("DELETE FROM projects WHERE id = ?1", [stale])
                .map_err(|err| self.map_rusqlite(err))?;
        }

        let mut to_upsert: Vec<&Project> = Vec::new();
        let mut to_write_notes: Vec<&Project> = Vec::new();
        for project in after {
            let state = RowState {
                row: project_fingerprint(project),
                notes: notes_fingerprint(project),
            };
            match before.get(&project.id) {
                Some(previous) if *previous == state => {}
                Some(previous) => {
                    // A note-only edit skips the row UPSERT (and its unique
                    // index rewrite); a row-only edit skips the note table.
                    if previous.row != state.row {
                        to_upsert.push(project);
                    }
                    if previous.notes != state.notes {
                        to_write_notes.push(project);
                    }
                }
                None => {
                    to_upsert.push(project);
                    // A brand-new row has no note rows to clear; skip the
                    // DELETE/prepare when there is nothing to write.
                    if !project.notes.is_empty() {
                        to_write_notes.push(project);
                    }
                }
            }
        }

        self.park_colliding_paths(conn, &to_upsert)?;

        // One statement serves both cases: `ON CONFLICT` rewrites a row that
        // is already there and inserts one that is not.
        if !to_upsert.is_empty() {
            let mut upsert = conn
                .prepare(UPSERT_PROJECT)
                .map_err(|err| self.map_rusqlite(err))?;
            for project in to_upsert {
                self.execute_project(&mut upsert, project)?;
            }
        }
        for project in to_write_notes {
            write_notes(conn, project).map_err(|err| self.map_rusqlite(err))?;
        }
        Ok(())
    }

    fn map_rusqlite(&self, err: rusqlite::Error) -> Error {
        if let rusqlite::Error::SqliteFailure(code, _) = &err {
            if matches!(
                code.code,
                ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked
            ) {
                return Error::LockTimeout(self.path.clone());
            }
            // A symlink swapped in between the check and the open: report it
            // as the same refusal instead of a generic SQLite error.
            if code.extended_code == rusqlite::ffi::SQLITE_CANTOPEN_SYMLINK {
                return Error::SymlinkedPath {
                    kind: "SQLite database",
                    path: self.path.clone(),
                };
            }
        }
        self.storage_err(format!("could not access the database: {err}"))
    }

    fn storage_err(&self, message: String) -> Error {
        Error::Storage(format!("{}: {message}", self.path.display()))
    }
}

impl SqliteStore {
    pub fn load(&self) -> Result<Vec<Project>> {
        self.refuse_db_files()?;
        // A missing database is an empty index; reads must not create files.
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        // The open is writable on purpose: a v1/v2 database upgrades here on
        // first use, and SQLite's WAL needs write access beside the file even
        // for reads (a read-only data directory fails reads too). Deliberate,
        // not a bug — see `load_readonly` for the test-only probing path.
        let mut conn = self.open()?;
        // Projects and notes come from two statements; a deferred read
        // transaction keeps them on one snapshot so a concurrent writer
        // cannot tear the pair.
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(|err| self.map_rusqlite(err))?;
        let projects = self.load_projects(&transaction)?;
        transaction.commit().map_err(|err| self.map_rusqlite(err))?;
        Ok(projects)
    }

    /// Whether the index holds no projects, without decoding the whole table.
    pub fn is_empty(&self) -> Result<bool> {
        self.refuse_db_files()?;
        if !self.path.exists() {
            return Ok(true);
        }
        let conn = self.open()?;
        let any: i64 = conn
            .query_row("SELECT EXISTS (SELECT 1 FROM projects)", [], |row| {
                row.get(0)
            })
            .map_err(|err| self.map_rusqlite(err))?;
        Ok(any == 0)
    }

    pub fn update<R>(&self, f: impl FnOnce(&mut Vec<Project>) -> Result<R>) -> Result<R> {
        self.update_with_timeout(BUSY_TIMEOUT, f)
    }

    pub fn record_use(&self, id: &str, now: DateTime<Utc>) -> Result<()> {
        let mut conn = self.open()?;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| self.map_rusqlite(err))?;

        let stamp = now.to_rfc3339_opts(SecondsFormat::Micros, true);
        let updated = transaction
            .execute(
                "UPDATE projects SET last_used_at = ?1, \
                 use_count = MIN(use_count + 1, 9223372036854775807) WHERE id = ?2",
                rusqlite::params![&stamp, id],
            )
            .map_err(|err| self.map_rusqlite(err))?;

        // A vanished id is ignored, matching the JSON backend's update path;
        // inserting for it would violate the foreign key anyway.
        if updated > 0 {
            transaction
                .execute(
                    "INSERT INTO usage (project_id, used_at) VALUES (?1, ?2)",
                    rusqlite::params![id, &stamp],
                )
                .map_err(|err| self.map_rusqlite(err))?;
            transaction
                .execute(
                    "DELETE FROM usage WHERE project_id = ?1 AND id NOT IN \
                     (SELECT id FROM usage WHERE project_id = ?1 \
                      ORDER BY used_at DESC, id DESC LIMIT ?2)",
                    rusqlite::params![id, USAGE_KEEP as i64],
                )
                .map_err(|err| self.map_rusqlite(err))?;
        }

        transaction.commit().map_err(|err| self.map_rusqlite(err))?;
        Ok(())
    }

    pub fn recent_uses(&self, id: &str, limit: usize) -> Result<Vec<DateTime<Utc>>> {
        self.refuse_db_files()?;
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let conn = self.open()?;
        let mut statement = conn
            .prepare(
                "SELECT used_at FROM usage WHERE project_id = ?1 \
                 ORDER BY used_at DESC, id DESC LIMIT ?2",
            )
            .map_err(|err| self.map_rusqlite(err))?;
        let rows = statement
            .query_map(
                rusqlite::params![id, i64::try_from(limit).unwrap_or(i64::MAX)],
                |row| parse_time(&row.get::<_, String>(0)?, 0),
            )
            .map_err(|err| self.map_rusqlite(err))?;

        let mut times = Vec::new();
        for row in rows {
            times.push(row.map_err(|err| self.map_rusqlite(err))?);
        }
        Ok(times)
    }

    pub fn schema_version(&self) -> Result<Option<u32>> {
        self.refuse_db_files()?;
        if !self.path.exists() {
            return Ok(None);
        }
        let conn = self.open()?;
        Ok(Some(self.read_schema_version(&conn)?))
    }

    /// [`load`](Self::load) without the notes and profile columns: the
    /// query-only path (`goto`, `complete`, `list`) that never reads them and
    /// should not pay for their decodes.
    pub fn load_lean(&self) -> Result<Vec<Project>> {
        self.refuse_db_files()?;
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let conn = self.open()?;
        self.load_projects_lean(&conn)
    }

    /// The project id for the exact canonical `path`, via the UNIQUE index.
    /// Used by the `cd` hook so it does not load the entire index on every
    /// `cd`.
    pub fn id_for_path(&self, path: &str) -> Result<Option<String>> {
        self.refuse_db_files()?;
        if !self.path.exists() {
            return Ok(None);
        }
        let conn = self.open()?;
        conn.query_row("SELECT id FROM projects WHERE path = ?1", [path], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|err| self.map_rusqlite(err))
    }

    /// The entry profile for the project at `path`, if any: one indexed
    /// lookup, the cost `enter` pays on every wrapper jump. A missing
    /// database or an unknown path is `None`.
    pub fn profile_for_path(&self, path: &str) -> Result<Option<ProjectProfile>> {
        self.refuse_db_files()?;
        if !self.path.exists() {
            return Ok(None);
        }
        let conn = self.open()?;
        let row = conn
            .query_row(
                "SELECT env, enter_cmd FROM projects WHERE path = ?1",
                [path],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                    ))
                },
            )
            .optional()
            .map_err(|err| self.map_rusqlite(err))?;
        let Some((env, enter_cmd)) = row else {
            return Ok(None);
        };
        let env = match env {
            Some(raw) => serde_json::from_str(&raw)
                .map_err(|err| self.storage_err(format!("unreadable profile JSON: {err}")))?,
            None => BTreeMap::new(),
        };
        Ok(Some(ProjectProfile { env, enter_cmd }))
    }
}

/// A project's entry profile: what `enter` applies on a wrapper jump.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectProfile {
    pub env: BTreeMap<String, String>,
    pub enter_cmd: Option<String>,
}

/// Binds one project to the named parameters every statement shares.
/// One project's row, hashed: the change detection behind `update`'s diff.
///
/// Every column `execute_project` writes feeds the hash — including
/// `git.is_some()`, which the `:git` column persists separately from the two
/// remote strings (a repository with no remote is `Some` with two `None`s).
/// A 64-bit collision would skip one row's rewrite (never corrupt another
/// row); the alternative was deep-cloning the whole index on every mutation.
fn project_fingerprint(project: &Project) -> u64 {
    let mut hasher = DefaultHasher::new();
    project.id.hash(&mut hasher);
    project.name.hash(&mut hasher);
    project.path.hash(&mut hasher);
    project.aliases.hash(&mut hasher);
    project.tags.hash(&mut hasher);
    project.created_at.hash(&mut hasher);
    project.last_used_at.hash(&mut hasher);
    project.use_count.hash(&mut hasher);
    project.pinned.hash(&mut hasher);
    project.git.is_some().hash(&mut hasher);
    project
        .git
        .as_ref()
        .and_then(|git| git.remote_name.as_deref())
        .hash(&mut hasher);
    project
        .git
        .as_ref()
        .and_then(|git| git.remote_url.as_deref())
        .hash(&mut hasher);
    project.kind.label().hash(&mut hasher);
    project.env.hash(&mut hasher);
    project.enter_cmd.hash(&mut hasher);
    hasher.finish()
}

/// The note rows alone, so an unrelated mutation does not rewrite them.
fn notes_fingerprint(project: &Project) -> u64 {
    let mut hasher = DefaultHasher::new();
    project.notes.hash(&mut hasher);
    hasher.finish()
}

/// The baseline of one stored project: the row columns and the note rows,
/// hashed separately because they are rewritten separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RowState {
    row: u64,
    notes: u64,
}

impl SqliteStore {
    /// Writes one project row. Serialization failures and a non-UTF-8 path
    /// are crate errors; database failures keep `map_rusqlite`'s
    /// classification (a busy database still becomes `LockTimeout`).
    fn execute_project(
        &self,
        statement: &mut rusqlite::Statement<'_>,
        project: &Project,
    ) -> Result<usize> {
        // The index stores UTF-8 paths; a lossy round-trip would point somewhere
        // else, so a non-UTF-8 path is refused instead of silently mangled.
        let path = project
            .path
            .to_str()
            .ok_or_else(|| Error::NonUtf8Path(project.path.clone()))?;
        let aliases = serde_json::to_string(&project.aliases)
            .map_err(|err| Error::Storage(format!("could not serialize aliases: {err}")))?;
        let tags = serde_json::to_string(&project.tags)
            .map_err(|err| Error::Storage(format!("could not serialize tags: {err}")))?;
        // Empty profiles are stored as NULL instead of `{}` so every row load
        // does not parse JSON just to get an empty map.
        let env =
            if project.env.is_empty() {
                None
            } else {
                Some(serde_json::to_string(&project.env).map_err(|err| {
                    Error::Storage(format!("could not serialize the profile: {err}"))
                })?)
            };
        let written = statement
            .execute(rusqlite::named_params! {
                ":id": &project.id,
                ":name": &project.name,
                ":path": path,
                ":aliases": &aliases,
                ":tags": &tags,
                ":created_at": project.created_at.to_rfc3339_opts(SecondsFormat::Micros, true),
                ":last_used_at": project
                    .last_used_at
                    .map(|when| when.to_rfc3339_opts(SecondsFormat::Micros, true)),
                ":use_count": i64::try_from(project.use_count).unwrap_or(i64::MAX),
                ":pinned": i64::from(project.pinned),
                ":git": i64::from(project.git.is_some()),
                ":git_remote_name": project.git.as_ref().and_then(|git| git.remote_name.as_deref()),
                ":git_remote_url": project.git.as_ref().and_then(|git| git.remote_url.as_deref()),
                ":kind": project.kind.label(),
                ":env": env.as_deref(),
                ":enter_cmd": project.enter_cmd.as_deref(),
            })
            .map_err(|err| self.map_rusqlite(err))?;
        Ok(written)
    }
}

/// Replaces one project's note rows with the in-memory list.
fn write_notes(conn: &Connection, project: &Project) -> rusqlite::Result<()> {
    conn.execute("DELETE FROM notes WHERE project_id = ?1", [&project.id])?;
    let mut insert =
        conn.prepare("INSERT INTO notes (project_id, seq, text) VALUES (?1, ?2, ?3)")?;
    for (seq, text) in project.notes.iter().enumerate() {
        insert.execute(rusqlite::params![&project.id, seq as i64, text])?;
    }
    Ok(())
}

/// Whether the notes table has any rows; the cheap index probe that keeps the
/// full load from attaching notes on the common no-notes index.
fn notes_are_empty(conn: &Connection) -> rusqlite::Result<bool> {
    let any: i64 = conn.query_row("SELECT EXISTS (SELECT 1 FROM notes)", [], |row| row.get(0))?;
    Ok(any == 0)
}

/// The base row mapper, without the profile columns (positions 13/14) or
/// notes; [`row_to_project`] overlays both.
fn row_to_project_base(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    let aliases: String = row.get(3)?;
    let tags: String = row.get(4)?;
    let created_at: String = row.get(5)?;
    let last_used_at: Option<String> = row.get(6)?;
    let use_count: i64 = row.get(7)?;
    let pinned: i64 = row.get(8)?;
    let git: i64 = row.get(9)?;
    let kind: Option<String> = row.get(12)?;

    Ok(Project {
        id: row.get(0)?,
        name: row.get(1)?,
        path: PathBuf::from(row.get::<_, String>(2)?),
        aliases: serde_json::from_str(&aliases).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(err))
        })?,
        tags: serde_json::from_str(&tags).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err))
        })?,
        created_at: parse_time(&created_at, 5)?,
        last_used_at: last_used_at
            .as_deref()
            .map(|raw| parse_time(raw, 6))
            .transpose()?,
        use_count: use_count.max(0) as u64,
        pinned: pinned != 0,
        git: if git != 0 {
            Some(GitInfo {
                remote_name: row.get(10)?,
                remote_url: row.get(11)?,
            })
        } else {
            None
        },
        kind: kind.as_deref().map_or(Kind::Unknown, Kind::parse),
        env: BTreeMap::new(),
        enter_cmd: None,
        notes: Vec::new(),
    })
}

fn row_to_project(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    let mut project = row_to_project_base(row)?;
    let env: Option<String> = row.get(13)?;
    let enter_cmd: Option<String> = row.get(14)?;
    project.env = match env {
        Some(raw) => serde_json::from_str(&raw).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                13,
                rusqlite::types::Type::Text,
                Box::new(err),
            )
        })?,
        None => BTreeMap::new(),
    };
    project.enter_cmd = enter_cmd;
    Ok(project)
}

fn parse_time(raw: &str, column: usize) -> rusqlite::Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|when| when.with_timezone(&Utc))
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                column,
                rusqlite::types::Type::Text,
                Box::new(err),
            )
        })
}

/// Creates the database file with mode `0600` up front, so SQLite never
/// creates it with wider permissions. The WAL and shared-memory files copy
/// the database's mode.
///
/// Every caller refuses a symlink or non-regular file on this path first
/// (`refuse_non_regular`), so this only ever creates a regular file or steps
/// aside for one.
fn create_private_file(path: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600);
    match options.open(path) {
        Ok(_) => Ok(()),
        // Another process created it between the store's check and this open.
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Project;
    use chrono::Timelike;
    use rusqlite::params;

    /// The store keeps microseconds; test expectations use the same precision.
    fn micros(when: DateTime<Utc>) -> DateTime<Utc> {
        when.with_nanosecond(when.nanosecond() / 1000 * 1000)
            .expect("truncated nanos are valid")
    }

    fn project(name: &str) -> Project {
        Project::for_test(name, &format!("/tmp/{name}"))
    }

    fn store(dir: &tempfile::TempDir) -> SqliteStore {
        SqliteStore::new(dir.path().join("projects.db"))
    }

    #[test]
    fn missing_file_reads_as_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(store(&dir).load().unwrap().is_empty());
    }

    #[test]
    fn a_note_only_update_writes_the_note_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        store
            .update(|projects| {
                projects[0].notes.push("a note".to_owned());
                Ok(())
            })
            .unwrap();
        assert_eq!(store.load().unwrap()[0].notes, vec!["a note".to_owned()]);
    }

    #[test]
    fn the_row_fingerprint_covers_every_mutable_field() {
        let base = project("alpha");
        assert_eq!(
            project_fingerprint(&base),
            project_fingerprint(&base.clone())
        );

        let changed = |change: &dyn Fn(&mut Project)| {
            let mut copy = base.clone();
            change(&mut copy);
            project_fingerprint(&copy) != project_fingerprint(&base)
        };

        assert!(changed(&|p| p.name = "beta".into()));
        assert!(changed(&|p| p.path = PathBuf::from("/tmp/beta")));
        assert!(changed(&|p| p.aliases.push("a".into())));
        assert!(changed(&|p| p.tags.push("t".into())));
        assert!(changed(&|p| p.created_at += chrono::Duration::seconds(1)));
        assert!(changed(&|p| p.last_used_at = Some(Utc::now())));
        assert!(changed(&|p| p.use_count += 1));
        assert!(changed(&|p| p.pinned = true));
        assert!(changed(&|p| {
            p.git = Some(GitInfo {
                remote_name: Some("origin".into()),
                remote_url: None,
            });
        }));
        assert!(changed(&|p| p.kind = Kind::Rust));
        assert!(changed(&|p| {
            p.env.insert("KEY".into(), "value".into());
        }));
        assert!(changed(&|p| p.enter_cmd = Some("echo hi".into())));
        assert!(
            changed(&|p| {
                p.git = Some(GitInfo {
                    remote_name: None,
                    remote_url: None,
                });
            }),
            "a repository without a remote is still Some, and the :git column stores that"
        );

        // Notes have their own fingerprint, so an unrelated mutation does not
        // rewrite the note table.
        let mut noted = base.clone();
        noted.notes.push("a note".into());
        assert_eq!(project_fingerprint(&noted), project_fingerprint(&base));
        assert_ne!(notes_fingerprint(&noted), notes_fingerprint(&base));
    }

    #[test]
    fn round_trips_projects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);

        let mut first = project("alpha");
        first.created_at = micros(first.created_at);
        first.aliases = vec!["a".into()];
        first.tags = vec!["rust".into()];
        first.pinned = true;
        first.use_count = 7;
        first.last_used_at = Some(micros(Utc::now()));
        first.git = Some(GitInfo {
            remote_name: Some("origin".into()),
            remote_url: Some("git@github.com:o/alpha.git".into()),
        });
        let mut second = project("beta");
        second.created_at = micros(second.created_at);

        store.save(&[first.clone(), second.clone()]).unwrap();
        let loaded = store.load().unwrap();

        assert_eq!(loaded, vec![first, second], "order must survive too");
    }

    #[test]
    fn newer_schema_version_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        let conn = Connection::open(store.path()).unwrap();
        conn.execute(
            "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        drop(conn);

        let err = store.load().unwrap_err();
        assert!(
            err.to_string().contains("newer version of overdosecd"),
            "error was: {err}"
        );
    }

    /// A schema-1 database, as v0.1.0 wrote it: no `kind` column.
    fn write_v1_database(path: &Path) {
        let conn = Connection::open(path).expect("open");
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;\n\
             CREATE TABLE projects (\n\
                 id TEXT PRIMARY KEY,\n\
                 name TEXT NOT NULL,\n\
                 path TEXT NOT NULL UNIQUE,\n\
                 aliases TEXT NOT NULL DEFAULT '[]',\n\
                 tags TEXT NOT NULL DEFAULT '[]',\n\
                 created_at TEXT NOT NULL,\n\
                 last_used_at TEXT,\n\
                 use_count INTEGER NOT NULL DEFAULT 0,\n\
                 pinned INTEGER NOT NULL DEFAULT 0,\n\
                 git INTEGER NOT NULL DEFAULT 0,\n\
                 git_remote_name TEXT,\n\
                 git_remote_url TEXT\n\
             ) STRICT;\n\
             INSERT INTO meta VALUES ('schema_version', '1');\n\
             INSERT INTO projects (id, name, path, created_at) \
                 VALUES ('a', 'alpha', '/x/alpha', '2026-01-01T00:00:00Z');",
        )
        .expect("v1 schema");
    }

    #[test]
    fn a_v1_database_migrates_once_with_a_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        write_v1_database(store.path());

        let projects = store.load().expect("a writable open migrates");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].kind, Kind::Unknown, "old rows read as unknown");
        assert_eq!(store.schema_version().unwrap(), Some(CURRENT_VERSION));

        let backup = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .find(|name| name.starts_with("projects.db.v1-"))
            .expect("a pre-migration copy is kept");
        assert!(dir.path().join(backup).exists());

        // The migrated database writes and reads the new columns.
        let mut projects = store.load().unwrap();
        projects[0].kind = Kind::Rust;
        projects[0].notes.push("survives".into());
        store.save(&projects).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded[0].kind, Kind::Rust);
        assert_eq!(loaded[0].notes, vec!["survives".to_owned()]);
    }

    /// A schema-2 database, as v0.2.0 wrote it: `kind` present, no notes
    /// table, no profile columns.
    fn write_v2_database(path: &Path) {
        let conn = Connection::open(path).expect("open");
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) STRICT;\n\
             CREATE TABLE projects (\n\
                 id TEXT PRIMARY KEY,\n\
                 name TEXT NOT NULL,\n\
                 path TEXT NOT NULL UNIQUE,\n\
                 aliases TEXT NOT NULL DEFAULT '[]',\n\
                 tags TEXT NOT NULL DEFAULT '[]',\n\
                 created_at TEXT NOT NULL,\n\
                 last_used_at TEXT,\n\
                 use_count INTEGER NOT NULL DEFAULT 0,\n\
                 pinned INTEGER NOT NULL DEFAULT 0,\n\
                 git INTEGER NOT NULL DEFAULT 0,\n\
                 git_remote_name TEXT,\n\
                 git_remote_url TEXT,\n\
                 kind TEXT\n\
             ) STRICT;\n\
             CREATE TABLE usage (\n\
                 id INTEGER PRIMARY KEY AUTOINCREMENT,\n\
                 project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,\n\
                 used_at TEXT NOT NULL\n\
             ) STRICT;\n\
             CREATE INDEX usage_project_time ON usage(project_id, used_at);\n\
             INSERT INTO meta VALUES ('schema_version', '2');\n\
             INSERT INTO projects (id, name, path, created_at, kind) \
                 VALUES ('a', 'alpha', '/x/alpha', '2026-01-01T00:00:00Z', 'rust');",
        )
        .expect("v2 schema");
    }

    #[test]
    fn a_v2_database_migrates_to_notes_and_profiles() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        write_v2_database(store.path());

        let projects = store.load().expect("a writable open migrates");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0].kind, Kind::Rust);
        assert!(projects[0].notes.is_empty() && projects[0].env.is_empty());
        assert_eq!(store.schema_version().unwrap(), Some(CURRENT_VERSION));

        let backup = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .find(|name| name.starts_with("projects.db.v2-"))
            .expect("a pre-migration copy is kept");
        assert!(dir.path().join(backup).exists());

        // Notes and the profile survive a write/read cycle.
        let mut projects = store.load().unwrap();
        projects[0].notes.push("first".into());
        projects[0].env.insert("EDITOR".into(), "vim".into());
        projects[0].enter_cmd = Some("echo hi".into());
        store.save(&projects).unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded[0].notes, vec!["first".to_owned()]);
        assert_eq!(loaded[0].env.get("EDITOR").map(String::as_str), Some("vim"));
        assert_eq!(loaded[0].enter_cmd.as_deref(), Some("echo hi"));
    }

    #[test]
    fn notes_ride_along_updates_and_cascade_on_removal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        store
            .update(|projects| {
                projects[0].notes = vec!["one".into(), "two".into()];
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store.load().unwrap()[0].notes,
            vec!["one".to_owned(), "two".to_owned()]
        );

        // Removing the project takes its note rows with it.
        store
            .update(|projects| {
                projects.clear();
                Ok(())
            })
            .unwrap();
        let conn = Connection::open(store.path()).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM notes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "note rows cascade away with the project");
    }

    #[test]
    fn the_by_path_lookup_uses_the_unique_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        // `enter` resolves a project by its canonical path on every wrapper
        // jump; the UNIQUE column must serve that without a scan.
        let conn = Connection::open(store.path()).unwrap();
        let mut statement = conn
            .prepare("EXPLAIN QUERY PLAN SELECT env, enter_cmd FROM projects WHERE path = ?1")
            .unwrap();
        let plans: Vec<String> = statement
            .query_map(["x"], |row| row.get::<_, String>(3))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(
            plans.iter().any(|plan| plan.contains("INDEX")),
            "expected an index search, got: {plans:?}"
        );
    }

    #[test]
    fn load_readonly_reports_an_old_schema_instead_of_migrating() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        write_v1_database(store.path());

        let err = store.load_readonly().unwrap_err();
        assert!(err.to_string().contains("older"), "error was: {err}");
        assert!(
            !fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().contains(".v1-")),
            "load_readonly must not migrate"
        );
    }

    #[test]
    fn update_saves_and_returns_the_closure_output() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);

        let output = store
            .update(|projects| {
                projects.push(project("alpha"));
                Ok(42)
            })
            .unwrap();

        assert_eq!(output, 42);
        assert_eq!(store.load().unwrap().len(), 1);
    }

    #[test]
    fn update_skips_the_save_when_the_closure_fails() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("existing")]).unwrap();

        let result: Result<()> = store.update(|projects| {
            projects.clear();
            Err(Error::NoMatch("x".into()))
        });

        assert!(matches!(result.unwrap_err(), Error::NoMatch(_)));
        assert_eq!(
            store.load().unwrap().len(),
            1,
            "a failing closure must not persist changes"
        );
    }

    #[test]
    fn update_touches_only_changed_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha"), project("bravo")]).unwrap();

        // A guard trigger proves the row is not rewritten: any UPDATE of
        // `bravo` aborts.
        let conn = Connection::open(store.path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER guard_bravo BEFORE UPDATE ON projects
             WHEN OLD.name = 'bravo'
             BEGIN SELECT RAISE(ABORT, 'bravo must not be rewritten'); END;",
        )
        .unwrap();
        drop(conn);

        let now = micros(Utc::now());
        store
            .update(|projects| {
                let project = projects
                    .iter_mut()
                    .find(|project| project.name == "alpha")
                    .unwrap();
                project.use_count += 1;
                project.last_used_at = Some(now);
                Ok(())
            })
            .unwrap();

        let loaded = store.load().unwrap();
        let alpha = loaded
            .iter()
            .find(|project| project.name == "alpha")
            .unwrap();
        assert_eq!(alpha.use_count, 1);
        assert_eq!(alpha.last_used_at, Some(now));

        let err = store
            .update(|projects| {
                let project = projects
                    .iter_mut()
                    .find(|project| project.name == "bravo")
                    .unwrap();
                project.use_count += 1;
                Ok(())
            })
            .unwrap_err();
        assert!(
            err.to_string().contains("bravo must not be rewritten"),
            "error was: {err}"
        );
    }

    #[test]
    fn removing_a_project_cascades_its_usage() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        let mut alpha = project("alpha");
        alpha.use_count = 1;
        store.save(&[alpha, project("bravo")]).unwrap();

        let conn = Connection::open(store.path()).unwrap();
        conn.execute(
            "INSERT INTO usage (project_id, used_at) VALUES (?1, ?2)",
            params!["alpha", "2026-09-30T00:00:00Z"],
        )
        .unwrap();
        drop(conn);

        store
            .update(|projects| {
                projects.retain(|project| project.id != "alpha");
                Ok(())
            })
            .unwrap();

        let conn = Connection::open(store.path()).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "delete must take the usage rows with it");
    }

    #[test]
    fn saving_keeps_usage_for_surviving_projects() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        let conn = Connection::open(store.path()).unwrap();
        conn.execute(
            "INSERT INTO usage (project_id, used_at) VALUES (?1, ?2)",
            params!["alpha", "2026-09-30T00:00:00Z"],
        )
        .unwrap();
        drop(conn);

        let mut renamed = project("alpha");
        renamed.name = "alpha-renamed".into();
        store.save(&[renamed]).unwrap();

        let conn = Connection::open(store.path()).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1, "upsert must not cascade-delete the usage log");
    }

    #[test]
    fn update_times_out_when_the_lock_is_held() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        let held = Connection::open(store.path()).unwrap();
        held.execute_batch("BEGIN IMMEDIATE").unwrap();

        let err = store
            .update_with_timeout(Duration::from_millis(50), |_| Ok(()))
            .unwrap_err();
        assert!(matches!(err, Error::LockTimeout(_)), "error was: {err:?}");

        held.execute_batch("ROLLBACK").unwrap();
        store
            .update(|_| Ok(()))
            .expect("the lock should be free after the rollback");
    }

    #[test]
    fn garbage_file_is_a_storage_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        fs::write(store.path(), "not a database").unwrap();

        let err = store.load().unwrap_err();
        assert_eq!(err.exit_code(), 3, "error was: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn database_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        let mode = fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the database must be private from creation");
    }

    #[test]
    fn record_use_appends_and_bumps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        let first = micros(Utc::now());
        let second = first + chrono::Duration::seconds(5);
        store.record_use("alpha", first).unwrap();
        store.record_use("alpha", second).unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(loaded[0].use_count, 2);
        assert_eq!(loaded[0].last_used_at, Some(second));

        assert_eq!(
            store.recent_uses("alpha", 10).unwrap(),
            vec![second, first],
            "history is newest first"
        );
        assert_eq!(
            store.recent_uses("alpha", 1).unwrap(),
            vec![second],
            "the limit keeps the newest jumps"
        );
    }

    #[test]
    fn same_second_history_is_ordered_chronologically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        // The early jump sits exactly on a whole second; the later one has a
        // fraction. Their string forms must not invert that order.
        let early = DateTime::parse_from_rfc3339("2026-11-13T10:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let later = DateTime::parse_from_rfc3339("2026-11-13T10:00:00.123456789Z")
            .unwrap()
            .with_timezone(&Utc);
        store.record_use("alpha", early).unwrap();
        store.record_use("alpha", later).unwrap();

        let recent = store.recent_uses("alpha", 10).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[1], early, "the older jump is listed last");
        assert!(recent[0] > recent[1], "the newer jump is listed first");
    }

    #[test]
    fn record_use_saturates_the_use_count() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        let conn = Connection::open(store.path()).unwrap();
        conn.execute(
            "UPDATE projects SET use_count = ?1 WHERE id = 'alpha'",
            [i64::MAX],
        )
        .unwrap();
        drop(conn);

        store.record_use("alpha", micros(Utc::now())).unwrap();

        let loaded = store.load().unwrap();
        assert_eq!(
            loaded[0].use_count,
            i64::MAX as u64,
            "the counter saturates instead of wrapping"
        );
    }

    #[test]
    fn record_use_ignores_a_vanished_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        store.record_use("ghost", Utc::now()).unwrap();

        let conn = Connection::open(store.path()).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0, "no usage row for a project that is not indexed");
    }

    #[test]
    fn usage_log_is_capped_per_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();

        let conn = Connection::open(store.path()).unwrap();
        conn.execute_batch("BEGIN").unwrap();
        for index in 0..USAGE_KEEP + 10 {
            conn.execute(
                "INSERT INTO usage (project_id, used_at) VALUES (?1, ?2)",
                params!["alpha", format!("2026-01-01T00:00:00.{index:09}Z")],
            )
            .unwrap();
        }
        conn.execute_batch("COMMIT").unwrap();
        drop(conn);

        store.record_use("alpha", Utc::now()).unwrap();

        let conn = Connection::open(store.path()).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, USAGE_KEEP as i64, "the oldest rows are pruned");
    }

    #[cfg(unix)]
    #[test]
    fn dangling_db_symlink_and_sidecar_symlinks_are_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        let missing = dir.path().join("nope.db");
        std::os::unix::fs::symlink(&missing, store.path()).expect("dangling db symlink");

        for err in [
            store.load().unwrap_err(),
            store.load_lean().unwrap_err(),
            store.is_empty().unwrap_err(),
            store.profile_for_path("/tmp/a").unwrap_err(),
            store.id_for_path("/tmp/a").unwrap_err(),
            store.recent_uses("a", 5).unwrap_err(),
            store.schema_version().unwrap_err(),
            store.load_readonly().unwrap_err(),
        ] {
            assert!(matches!(err, Error::SymlinkedPath { .. }), "{err:?}");
        }

        // Real DB + symlinked sidecar for each of -wal, -shm, -journal.
        let dir2 = tempfile::tempdir().expect("tempdir");
        let store2 = self::store(&dir2);
        store2.save(&[project("alpha")]).unwrap();
        let real_sidecar = dir2.path().join("real-sidecar");
        fs::write(&real_sidecar, b"").unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = store2.path().as_os_str().to_os_string();
            sidecar.push(suffix);
            let sidecar = PathBuf::from(sidecar);
            let _ = fs::remove_file(&sidecar);
            std::os::unix::fs::symlink(&real_sidecar, &sidecar).expect("symlink sidecar");
            let err = store2.load().unwrap_err();
            assert!(
                matches!(err, Error::SymlinkedPath { .. }),
                "sidecar {suffix}: {err:?}"
            );
            fs::remove_file(&sidecar).unwrap();
        }
    }

    #[test]
    fn path_swaps_and_chains_succeed_in_update_and_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        let mut a = project("a");
        a.path = PathBuf::from("/tmp/p1");
        let mut b = project("b");
        b.path = PathBuf::from("/tmp/p2");
        store.save(&[a.clone(), b.clone()]).unwrap();

        // Swap in update.
        store
            .update(|projects| {
                projects[0].path = PathBuf::from("/tmp/p2");
                projects[1].path = PathBuf::from("/tmp/p1");
                Ok(())
            })
            .expect("swap succeeds in update");
        let loaded = store.load().unwrap();
        assert_eq!(loaded[0].path, PathBuf::from("/tmp/p2"));
        assert_eq!(loaded[1].path, PathBuf::from("/tmp/p1"));

        // Chain in save: a -> /tmp/p3, b -> /tmp/p2.
        a.path = PathBuf::from("/tmp/p3");
        b.path = PathBuf::from("/tmp/p2");
        store
            .save(&[a.clone(), b.clone()])
            .expect("chain succeeds in save");
        let loaded = store.load().unwrap();
        assert_eq!(loaded[0].path, PathBuf::from("/tmp/p3"));
        assert_eq!(loaded[1].path, PathBuf::from("/tmp/p2"));

        // True duplicates still fail cleanly.
        let err = store
            .update(|projects| {
                projects[0].path = PathBuf::from("/tmp/p2");
                Ok(())
            })
            .unwrap_err();
        assert!(err.to_string().contains("UNIQUE"), "{err}");
    }

    #[test]
    fn id_for_path_uses_the_unique_index() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        assert_eq!(store.id_for_path("/tmp/alpha").unwrap(), None);
        store.save(&[project("alpha")]).unwrap();
        assert_eq!(
            store.id_for_path("/tmp/alpha").unwrap().as_deref(),
            Some("alpha")
        );
        assert_eq!(store.id_for_path("/tmp/missing").unwrap(), None);

        let conn = Connection::open(store.path()).unwrap();
        let mut statement = conn
            .prepare("EXPLAIN QUERY PLAN SELECT id FROM projects WHERE path = ?1")
            .unwrap();
        let plans: Vec<String> = statement
            .query_map(["x"], |row| row.get::<_, String>(3))
            .unwrap()
            .map(|row| row.unwrap())
            .collect();
        assert!(
            plans.iter().any(|plan| plan.contains("INDEX")),
            "expected an index search, got: {plans:?}"
        );
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path, mode: u32) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(path.as_os_str().as_bytes()).expect("nul-free path");
        // SAFETY: `c_path` is a valid NUL-terminated path.
        let result = unsafe { libc::mkfifo(c_path.as_ptr(), mode) };
        assert_eq!(
            result,
            0,
            "mkfifo {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
    }

    #[cfg(unix)]
    #[test]
    fn fifos_at_the_database_or_sidecars_are_refused_without_blocking() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let fifo_store = store(&dir);
        make_fifo(fifo_store.path(), 0o600);
        let err = fifo_store.load().unwrap_err();
        assert!(err.to_string().contains("non-regular"), "error: {err}");

        for suffix in ["-wal", "-shm", "-journal"] {
            let dir = tempfile::tempdir().expect("tempdir");
            let db_store = store(&dir);
            db_store.save(&[project("alpha")]).unwrap();
            // Evict the real sidecars so a read-only FIFO can take their name.
            for existing in ["-wal", "-shm", "-journal"] {
                let mut name = db_store.path().as_os_str().to_os_string();
                name.push(existing);
                let _ = fs::remove_file(PathBuf::from(name));
            }
            let mut sidecar = db_store.path().as_os_str().to_os_string();
            sidecar.push(suffix);
            let sidecar = PathBuf::from(sidecar);
            make_fifo(&sidecar, 0o600);
            fs::set_permissions(&sidecar, fs::Permissions::from_mode(0o400)).unwrap();
            let err = db_store.load().unwrap_err();
            assert!(
                err.to_string().contains("non-regular"),
                "sidecar {suffix}: {err}"
            );
        }
    }

    #[test]
    fn duplicate_ids_are_refused_by_save() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        let first = project("alpha");
        let second = project("beta");
        let mut duplicate = second.clone();
        duplicate.id = first.id.clone();
        let err = store.save(&[first, duplicate]).unwrap_err();
        assert!(err.to_string().contains("duplicate project id"), "{err}");
        assert!(
            !store.path().exists(),
            "the save is refused before any file is created"
        );
    }

    #[test]
    fn empty_profiles_are_stored_as_null() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();
        let conn = Connection::open(store.path()).unwrap();
        let raw: Option<String> = conn
            .query_row("SELECT env FROM projects WHERE id = 'alpha'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(raw, None, "an empty env map is NULL, not `{{}}`");
        drop(conn);
        assert!(
            store
                .profile_for_path("/tmp/alpha")
                .unwrap()
                .expect("profile row")
                .env
                .is_empty()
        );
    }

    #[test]
    fn unsupported_schema_version_zero_creates_no_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = store(&dir);
        store.save(&[project("alpha")]).unwrap();
        let conn = Connection::open(store.path()).unwrap();
        conn.execute(
            "UPDATE meta SET value = '0' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
        drop(conn);

        let err = store.load().unwrap_err();
        assert!(err.to_string().contains("unsupported schema version 0"));
        assert!(
            !fs::read_dir(dir.path())
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().contains(".v0-")),
            "no .v0- backup may be created for an unsupported version"
        );
    }
}
