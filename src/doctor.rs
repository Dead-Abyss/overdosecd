use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::paths;
use crate::project::{self, GitInfo, Kind, Project};

/// A problem found by [`inspect`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Issue {
    /// The project's directory no longer exists.
    StalePath {
        id: String,
        name: String,
        path: PathBuf,
    },

    /// Two or more projects share a name (case-insensitively).
    DuplicateName { name: String, count: usize },

    /// A quarantined index file is lying next to the live one.
    QuarantineFile(PathBuf),

    /// SQLite sidecar files (`-wal`, `-shm`, `-journal`) exist without their
    /// database, usually after a crash.
    StrayFile(PathBuf),

    /// A legacy `projects.json` is still present: the one-shot migration did
    /// not get to move it aside (usually because the database already holds
    /// projects).
    LegacyJson { path: PathBuf },

    /// The config still sets the retired `[storage] backend` key.
    DeprecatedStorageKey,

    /// The index file mode is wider than `0600`; `0600` includes the owner
    /// write bit, so a read-only file lands here too.
    IndexPermissions { path: PathBuf, mode: u32 },

    /// The home-discovery cache mode is wider than `0600`.
    CachePermissions { path: PathBuf, mode: u32 },

    /// The `cd` hook visit store or its lock file mode is not `0600`.
    VisitsPermissions { path: PathBuf, mode: u32 },

    /// A SQLite sidecar (`-wal`, `-shm`, `-journal`) or the migration lock
    /// file mode is not `0600`; the WAL can hold uncheckpointed plaintext.
    SidecarPermissions { path: PathBuf, mode: u32 },

    /// A stored project path is relative (violating the absolute-path invariant).
    RelativePath { name: String, path: PathBuf },

    /// A stored profile env key is not a valid shell identifier.
    InvalidEnvKey { project: String, key: String },

    /// An indexed name, alias, tag, or path contains control characters a
    /// terminal would interpret (entries written before the guard existed).
    ControlInValue {
        project: String,
        field: &'static str,
        value: String,
    },

    /// The data directory has no write permission.
    DataDirNotWritable(PathBuf),

    /// The data directory mode is wider than `0700`.
    DataDirPermissions { path: PathBuf, mode: u32 },

    /// The config file exists but could not be read or parsed.
    ConfigProblem { path: PathBuf, message: String },

    /// A store file (index, cache, counters) is a symbolic link, which
    /// overdosecd refuses: the target could belong to someone else.
    SymlinkedFile(PathBuf),
}

/// Everything [`inspect`] found, including nothing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub issues: Vec<Issue>,
}

impl Report {
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }
}

/// Runs the read-only checks against an already-loaded index.
///
/// The permission checks target the database; the legacy JSON file is still
/// inspected (quarantine leftovers, a migration that did not run), but
/// nothing is written or quarantined here.
pub fn inspect(data_dir: &Path, projects: &[Project]) -> Report {
    let mut issues = Vec::new();

    for project in projects {
        if !project.path.is_absolute() {
            issues.push(Issue::RelativePath {
                name: project.name.clone(),
                path: project.path.clone(),
            });
        } else if !project::is_live(&project.path) {
            // A directory replaced by a regular file is stale too: `exists()`
            // alone would report it healthy.
            issues.push(Issue::StalePath {
                id: project.id.clone(),
                name: project.name.clone(),
                path: project.path.clone(),
            });
        }
    }

    for project in projects {
        let mut report = |field: &'static str, value: &str| {
            if crate::sanitize::contains_dangerous(value) {
                issues.push(Issue::ControlInValue {
                    project: project.name.clone(),
                    field,
                    value: value.to_owned(),
                });
            }
        };
        report("name", &project.name);
        for alias in &project.aliases {
            report("alias", alias);
        }
        for tag in &project.tags {
            report("tag", tag);
        }
        for note in &project.notes {
            report("note", note);
        }
        // Profiles are written through the same guards, but a planted index
        // can carry anything; `profile show` is a human-facing sink.
        for (key, value) in &project.env {
            report("env key", key);
            report("env value", value);
        }
        if let Some(command) = &project.enter_cmd {
            report("enter command", command);
        }
        let path = project.path.to_string_lossy();
        report("path", &path);
        // Git metadata is read from a repository's own `.git` files, so it is
        // attacker-controlled by construction. `add` refuses to store a dirty
        // remote; this catches rows written before the guard or by a planted
        // index, and the same check covers the legacy control-character class.
        if let Some(git) = &project.git {
            if let Some(name) = &git.remote_name {
                report("git remote name", name);
            }
            if let Some(url) = &git.remote_url {
                report("git remote URL", url);
            }
        }
        for key in project.env.keys() {
            if !crate::sanitize::contains_dangerous(key) && !crate::enter::valid_env_name(key) {
                issues.push(Issue::InvalidEnvKey {
                    project: project.name.clone(),
                    key: key.clone(),
                });
            }
        }
    }

    let mut order: HashMap<String, usize> = HashMap::new();
    let mut names: Vec<(String, usize)> = Vec::new();
    for project in projects {
        let key = project.name.to_lowercase();
        if let Some(&index) = order.get(&key) {
            names[index].1 += 1;
        } else {
            order.insert(key, names.len());
            names.push((project.name.clone(), 1));
        }
    }
    for (name, count) in names {
        if count > 1 {
            issues.push(Issue::DuplicateName { name, count });
        }
    }

    let json_path = paths::store_file(data_dir);
    let db_path = paths::sqlite_file(data_dir);
    let index_path = db_path.clone();

    // A link where a store file belongs can point into a directory someone
    // else controls; every open refuses it, and this is where it is reported.
    let mut store_files = vec![
        json_path.clone(),
        db_path.clone(),
        crate::discovery::cache_path(data_dir),
        crate::hook::file_path(data_dir),
        crate::hook::lock_path(data_dir),
        crate::migrate::lock_path(data_dir),
    ];
    for (sidecar, _) in paths::sqlite_sidecars(&db_path) {
        store_files.push(sidecar);
    }
    for path in store_files {
        if let Ok(metadata) = fs::symlink_metadata(&path)
            && metadata.file_type().is_symlink()
        {
            issues.push(Issue::SymlinkedFile(path));
        }
    }

    // A legacy file still on disk after the startup migration means the
    // migration refused (a populated database, a hostile link); it stays
    // untouched. A link is reported above instead.
    if fs::symlink_metadata(&json_path).is_ok_and(|meta| !meta.file_type().is_symlink()) {
        issues.push(Issue::LegacyJson {
            path: json_path.clone(),
        });
    }

    // `store::json` quarantines corrupt indexes as `<file>.corrupt-<stamp>`;
    // only the JSON backend ever creates those, whichever backend is active.
    if let Ok(entries) = fs::read_dir(data_dir)
        && let Some(prefix) = json_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| format!("{name}.corrupt-"))
    {
        let mut quarantined: Vec<PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&prefix))
            })
            .collect();
        quarantined.sort();
        issues.extend(quarantined.into_iter().map(Issue::QuarantineFile));
    }

    if fs::symlink_metadata(&db_path).is_err() {
        for (stray, _) in paths::sqlite_sidecars(&db_path) {
            if fs::symlink_metadata(&stray).is_ok_and(|meta| !meta.file_type().is_symlink()) {
                issues.push(Issue::StrayFile(stray));
            }
        }
    }

    if let Some(mode) = owner_rw_mode(&index_path)
        && mode != 0o600
    {
        issues.push(Issue::IndexPermissions {
            path: index_path,
            mode,
        });
    }
    // The WAL/SHM/journal carry uncheckpointed data; the migration lock is
    // created 0600 too. A wider mode is reported like the database's own.
    let mut sidecars: Vec<PathBuf> = paths::sqlite_sidecars(&db_path)
        .into_iter()
        .map(|(sidecar, _)| sidecar)
        .collect();
    sidecars.push(crate::migrate::lock_path(data_dir));
    for sidecar in sidecars {
        if let Some(mode) = owner_rw_mode(&sidecar)
            && mode != 0o600
        {
            issues.push(Issue::SidecarPermissions {
                path: sidecar,
                mode,
            });
        }
    }
    if let Ok(metadata) = fs::metadata(data_dir) {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode() & 0o777;
        if !dir_is_writable(data_dir, mode) {
            issues.push(Issue::DataDirNotWritable(data_dir.to_path_buf()));
        }
        if mode & 0o077 != 0 {
            issues.push(Issue::DataDirPermissions {
                path: data_dir.to_path_buf(),
                mode,
            });
        }
    }
    let cache_path = crate::discovery::cache_path(data_dir);
    if let Some(mode) = owner_rw_mode(&cache_path)
        && mode != 0o600
    {
        issues.push(Issue::CachePermissions {
            path: cache_path,
            mode,
        });
    }
    for visits_path in [
        crate::hook::file_path(data_dir),
        crate::hook::lock_path(data_dir),
    ] {
        if let Some(mode) = owner_rw_mode(&visits_path)
            && mode != 0o600
        {
            issues.push(Issue::VisitsPermissions {
                path: visits_path,
                mode,
            });
        }
    }

    Report { issues }
}

/// The `0600`-style permission bits of a regular file (never following a
/// symlink), when it can be read.
fn owner_rw_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.permissions().mode() & 0o777)
}

/// Whether `data_dir` is writable by the owner (checks owner write bit so
/// modes like `0o575` are caught even when group/other have write, plus
/// `access(W_OK)` for read-only mounts).
fn dir_is_writable(path: &Path, mode: u32) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    if mode & 0o200 == 0 {
        return false;
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated string.
    unsafe { libc::access(c_path.as_ptr(), libc::W_OK) == 0 }
}

/// A change the user chose for a stale project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Repair {
    Relocate { id: String, path: PathBuf },
    Remove { id: String },
}

/// A repair whose filesystem metadata (git remote, project kind) has already
/// been detected outside the store lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedRepair {
    Relocate {
        id: String,
        path: PathBuf,
        git: Option<GitInfo>,
        kind: Kind,
    },
    Remove {
        id: String,
    },
}

/// Detects git metadata and project kind for each repair *outside* the store
/// lock, so [`apply_repairs`] performs no filesystem I/O under `BEGIN IMMEDIATE`.
pub fn prepare_repairs(repairs: &[Repair]) -> Vec<PreparedRepair> {
    repairs
        .iter()
        .map(|repair| match repair {
            Repair::Relocate { id, path } => PreparedRepair::Relocate {
                id: id.clone(),
                path: path.clone(),
                git: GitInfo::detect(path),
                kind: project::kind_of(path),
            },
            Repair::Remove { id } => PreparedRepair::Remove { id: id.clone() },
        })
        .collect()
}

/// Walks the stale projects, asking what to do with each.
///
/// Answers come from `input`; prompts and per-answer notes go to `output`, so
/// callers decide which streams to use. No index lock is held here — the
/// caller detects metadata with [`prepare_repairs`] and applies it under the
/// lock with [`apply_repairs`].
pub fn fix_session(
    projects: &[Project],
    home: Option<&Path>,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Vec<Repair>> {
    let mut repairs = Vec::new();
    let mut claimed: HashSet<PathBuf> = HashSet::new();

    for project in projects
        .iter()
        .filter(|project| project.path.is_absolute() && !project::is_live(&project.path))
    {
        writeln!(
            output,
            "stale project `{}` -> {}",
            crate::sanitize::text(&project.name),
            crate::sanitize::path(&project.path)
        )?;

        loop {
            write!(output, "  [s]kip, [r]emove, [q]uit, or a new path: ")?;
            output.flush()?;
            let Some(answer) = read_answer(input)? else {
                writeln!(output, "  input ended; stopping")?;
                return Ok(repairs);
            };

            match classify(&answer) {
                Answer::Skip => break,
                Answer::Quit => return Ok(repairs),
                Answer::Invalid => {
                    writeln!(output, "  expected [s]kip, [r]emove, [q]uit, or a path")?;
                }
                Answer::Remove => {
                    writeln!(output, "  marked for removal")?;
                    repairs.push(Repair::Remove {
                        id: project.id.clone(),
                    });
                    break;
                }
                Answer::Path(raw) => match validate_target(projects, &project.id, &raw, home) {
                    Ok(path) if claimed.contains(&path) => {
                        writeln!(output, "  {}", Error::PathTaken(path))?;
                    }
                    Ok(path) => {
                        writeln!(output, "  -> {}", crate::sanitize::path(&path))?;
                        claimed.insert(path.clone());
                        repairs.push(Repair::Relocate {
                            id: project.id.clone(),
                            path,
                        });
                        break;
                    }
                    Err(err) => writeln!(output, "  {err}")?,
                },
            }
        }
    }

    Ok(repairs)
}

/// Applies collected repairs in place, re-verifying every `id` without doing
/// filesystem I/O under the lock.
///
/// Returns how many repairs were applied. Targets that vanished, or whose new
/// path another process took meanwhile, are skipped rather than failing the
/// batch.
pub fn apply_repairs(projects: &mut Vec<Project>, repairs: &[PreparedRepair]) -> usize {
    let mut applied = 0;

    for repair in repairs {
        match repair {
            PreparedRepair::Remove { id } => {
                if let Some(index) = projects.iter().position(|project| project.id == *id) {
                    projects.remove(index);
                    applied += 1;
                }
            }
            PreparedRepair::Relocate {
                id,
                path,
                git,
                kind,
            } => {
                let taken = projects
                    .iter()
                    .any(|project| project.id != *id && project.path == *path);
                if taken {
                    continue;
                }
                if let Some(project) = projects.iter_mut().find(|project| project.id == *id) {
                    project.path = path.clone();
                    project.git = git.clone();
                    project.kind = *kind;
                    applied += 1;
                }
            }
        }
    }

    applied
}

enum Answer {
    Skip,
    Remove,
    Quit,
    Invalid,
    Path(String),
}

fn classify(answer: &str) -> Answer {
    let answer = answer.trim();
    if answer.is_empty() {
        return Answer::Invalid;
    }
    if answer.eq_ignore_ascii_case("s") || answer.eq_ignore_ascii_case("skip") {
        return Answer::Skip;
    }
    if answer.eq_ignore_ascii_case("r") || answer.eq_ignore_ascii_case("remove") {
        return Answer::Remove;
    }
    if answer.eq_ignore_ascii_case("q") || answer.eq_ignore_ascii_case("quit") {
        return Answer::Quit;
    }
    Answer::Path(answer.to_owned())
}

fn read_answer(input: &mut impl BufRead) -> Result<Option<String>> {
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        Ok(None)
    } else {
        Ok(Some(line))
    }
}

/// Expands and validates a replacement path for `id`: it must exist, be a
/// directory, and not belong to another project. Used by `doctor --fix` and
/// the picker's health view.
pub(crate) fn validate_target(
    projects: &[Project],
    id: &str,
    raw: &str,
    home: Option<&Path>,
) -> Result<PathBuf> {
    let canonical = project::require_dir(Path::new(raw), home)?;
    if projects
        .iter()
        .any(|project| project.id != id && project.path == canonical)
    {
        return Err(Error::PathTaken(canonical));
    }
    Ok(canonical)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Creates a fresh database with private permissions so only the check
    /// under test reports an issue.
    fn write_index(path: &Path) {
        fs::create_dir_all(path.parent().expect("index has a parent")).expect("create data dir");
        crate::store::sqlite::SqliteStore::new(path.to_path_buf())
            .save(&[])
            .expect("create database");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("chmod index");
        }
    }

    fn project(name: &str, path: &Path) -> Project {
        Project::for_test(name, path.to_str().expect("utf-8 path"))
    }

    /// A data directory with the mode `paths::ensure_dir` creates; the
    /// process umask can otherwise leave a plain `tempdir` group-readable,
    /// which would be reported by the check under test.
    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        }
        dir
    }

    #[test]
    fn clean_index_reports_nothing() {
        let dir = private_dir();
        let project_dir = dir.path().join("project");
        fs::create_dir_all(&project_dir).expect("create project dir");
        let index = dir.path().join("projects.db");
        write_index(&index);

        let report = inspect(dir.path(), &[project("alpha", &project_dir)]);
        assert!(report.is_clean(), "unexpected issues: {report:?}");
    }

    #[cfg(unix)]
    #[test]
    fn loose_data_directory_mode_is_reported() {
        use std::os::unix::fs::PermissionsExt;

        let dir = private_dir();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).expect("chmod 0755");

        let report = inspect(dir.path(), &[]);
        assert!(
            report.issues.contains(&Issue::DataDirPermissions {
                path: dir.path().to_path_buf(),
                mode: 0o755,
            }),
            "issues: {:?}",
            report.issues
        );

        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("restore 0700");
        assert!(inspect(dir.path(), &[]).issues.is_empty());
    }

    #[test]
    fn control_characters_are_reported() {
        let dir = private_dir();
        let good = dir.path().join("good");
        fs::create_dir_all(&good).expect("create project dir");
        let mut one = project("bad\u{1b}name", &good);
        one.tags.push("bad\ttag".into());
        let bad_path = dir.path().join("bad\u{7f}path");
        let mut two = project("plain", &bad_path);
        two.aliases.push("bad\u{9b}alias".into());

        let report = inspect(dir.path(), &[one, two]);
        let rendered: Vec<String> = report
            .issues
            .iter()
            .filter_map(|issue| match issue {
                Issue::ControlInValue { field, value, .. } => Some(format!("{field}={value:?}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            rendered,
            vec![
                r#"name="bad\u{1b}name""#.to_owned(),
                r#"tag="bad\ttag""#.to_owned(),
                r#"alias="bad\u{9b}alias""#.to_owned(),
                format!("path={:?}", bad_path.to_string_lossy()),
            ]
        );
    }

    #[test]
    fn stale_paths_are_reported() {
        let dir = private_dir();
        let index = dir.path().join("projects.db");
        write_index(&index);
        let missing = dir.path().join("gone");

        let sample = project("gone", &missing);
        let report = inspect(dir.path(), std::slice::from_ref(&sample));
        assert_eq!(
            report.issues,
            vec![Issue::StalePath {
                id: sample.id.clone(),
                name: "gone".to_owned(),
                path: missing,
            }]
        );
    }

    #[test]
    fn duplicate_names_are_reported_case_insensitively() {
        let dir = private_dir();
        let index = dir.path().join("projects.db");
        write_index(&index);
        let one = dir.path().join("one");
        let two = dir.path().join("two");
        fs::create_dir_all(&one).expect("create one");
        fs::create_dir_all(&two).expect("create two");

        let report = inspect(dir.path(), &[project("App", &one), project("app", &two)]);
        assert_eq!(
            report.issues,
            vec![Issue::DuplicateName {
                name: "App".to_owned(),
                count: 2,
            }]
        );
    }

    #[test]
    fn quarantine_files_are_reported() {
        let dir = private_dir();
        let index = dir.path().join("projects.db");
        write_index(&index);
        let quarantined = dir.path().join("projects.json.corrupt-20260101000000");
        fs::write(&quarantined, "{ not json").expect("write quarantine file");

        let report = inspect(dir.path(), &[]);
        assert_eq!(report.issues, vec![Issue::QuarantineFile(quarantined)]);
    }

    #[cfg(unix)]
    #[test]
    fn loose_index_permissions_are_reported() {
        use std::os::unix::fs::PermissionsExt;

        let dir = private_dir();
        let index = dir.path().join("projects.db");
        write_index(&index);

        fs::set_permissions(&index, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let report = inspect(dir.path(), &[]);
        assert_eq!(
            report.issues,
            vec![Issue::IndexPermissions {
                path: index.clone(),
                mode: 0o644,
            }]
        );

        fs::set_permissions(&index, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        assert!(inspect(dir.path(), &[]).is_clean());

        fs::set_permissions(&index, fs::Permissions::from_mode(0o400)).expect("chmod 0400");
        let report = inspect(dir.path(), &[]);
        assert_eq!(
            report.issues,
            vec![Issue::IndexPermissions {
                path: index,
                mode: 0o400,
            }],
            "a read-only file is also a wrong-mode file"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_data_dir_is_reported() {
        use std::os::unix::fs::PermissionsExt;

        let dir = private_dir();
        let data = dir.path().join("data");
        let index = data.join("projects.db");
        write_index(&index);

        fs::set_permissions(&data, fs::Permissions::from_mode(0o500)).expect("chmod 0500");
        let report = inspect(&data, &[]);
        assert_eq!(report.issues, vec![Issue::DataDirNotWritable(data.clone())]);

        // Restore write access so the tempdir can be cleaned up.
        fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }

    #[test]
    fn fix_session_collects_relocations_and_skips() {
        let dir = private_dir();
        let replacement = dir.path().join("replacement");
        fs::create_dir_all(&replacement).expect("create replacement");
        let projects = [
            project("one", &dir.path().join("missing-one")),
            project("two", &dir.path().join("missing-two")),
        ];

        let mut input = Cursor::new(format!("skip\n{}\n", replacement.display()));
        let mut output = Vec::new();
        let repairs = fix_session(&projects, None, &mut input, &mut output).expect("session");

        let canonical = project::normalize(&replacement).expect("canonicalize");
        assert_eq!(
            repairs,
            vec![Repair::Relocate {
                id: "two".to_owned(),
                path: canonical,
            }]
        );
        let log = String::from_utf8(output).expect("utf-8 log");
        assert!(log.contains("stale project `one`"));
        assert!(log.contains("stale project `two`"));
    }

    #[test]
    fn fix_session_removes_and_quits_early() {
        let dir = private_dir();
        let projects = [
            project("one", &dir.path().join("missing-one")),
            project("two", &dir.path().join("missing-two")),
            project("three", &dir.path().join("missing-three")),
        ];

        let mut input = Cursor::new("r\nq\ns\n");
        let mut output = Vec::new();
        let repairs = fix_session(&projects, None, &mut input, &mut output).expect("session");

        assert_eq!(
            repairs,
            vec![Repair::Remove {
                id: "one".to_owned(),
            }]
        );
    }

    #[test]
    fn fix_session_retries_after_invalid_answers() {
        let dir = private_dir();
        let healthy = dir.path().join("healthy");
        let replacement = dir.path().join("replacement");
        fs::create_dir_all(&healthy).expect("create healthy");
        fs::create_dir_all(&replacement).expect("create replacement");
        // Stored paths are canonical, so a raw tempdir path (under a
        // symlinked `/tmp`, for example) would not match the normalized
        // candidate.
        let projects = [
            project("stale", &dir.path().join("missing")),
            project("healthy", &project::normalize(&healthy).expect("normalize")),
        ];

        let input_text = format!(
            "\nno-such-directory\n{}\n{}\n",
            healthy.display(),
            replacement.display()
        );
        let mut input = Cursor::new(input_text);
        let mut output = Vec::new();
        let repairs = fix_session(&projects, None, &mut input, &mut output).expect("session");

        let canonical = project::normalize(&replacement).expect("canonicalize");
        assert_eq!(
            repairs,
            vec![Repair::Relocate {
                id: "stale".to_owned(),
                path: canonical,
            }]
        );
        let log = String::from_utf8(output).expect("utf-8 log");
        assert!(log.contains("expected [s]kip"));
        assert!(log.contains("directory does not exist"));
        assert!(log.contains("already uses this path"));
    }

    #[test]
    fn fix_session_expands_tilde_against_home() {
        let dir = private_dir();
        let replacement = dir.path().join("replacement");
        fs::create_dir_all(&replacement).expect("create replacement");
        let projects = [project("one", &dir.path().join("missing"))];

        let mut input = Cursor::new("~/replacement\n");
        let mut output = Vec::new();
        let repairs =
            fix_session(&projects, Some(dir.path()), &mut input, &mut output).expect("session");

        let canonical = project::normalize(&replacement).expect("canonicalize");
        assert_eq!(
            repairs,
            vec![Repair::Relocate {
                id: "one".to_owned(),
                path: canonical,
            }]
        );
    }

    #[test]
    fn fix_session_stops_at_input_end() {
        let dir = private_dir();
        let projects = [project("one", &dir.path().join("missing"))];

        let mut input = Cursor::new("");
        let mut output = Vec::new();
        let repairs = fix_session(&projects, None, &mut input, &mut output).expect("session");

        assert!(repairs.is_empty());
        let log = String::from_utf8(output).expect("utf-8 log");
        assert!(log.contains("input ended"));
    }

    #[test]
    fn apply_repairs_skips_vanished_and_taken_targets() {
        let dir = private_dir();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        let taken = dir.path().join("taken");
        for path in [&first, &second, &taken] {
            fs::create_dir_all(path).expect("create dir");
        }
        let mut projects = vec![
            project("first", &first),
            project("second", &second),
            project("taken", &taken),
        ];

        let repairs = vec![
            Repair::Relocate {
                id: "first".to_owned(),
                path: taken.clone(),
            },
            Repair::Remove {
                id: "vanished".to_owned(),
            },
            Repair::Remove {
                id: "second".to_owned(),
            },
        ];
        let applied = apply_repairs(&mut projects, &prepare_repairs(&repairs));

        assert_eq!(applied, 1, "only the removal of `second` applies");
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0].path, first, "the taken path must not be reused");
    }

    #[test]
    fn apply_repairs_redetects_git_metadata_and_kind() {
        let dir = private_dir();
        let old = dir.path().join("old");
        let new = dir.path().join("new");
        fs::create_dir_all(&old).expect("create old");
        fs::create_dir_all(&new).expect("create new");
        fs::create_dir_all(new.join(".git")).expect("create .git");
        fs::write(new.join("Cargo.toml"), "[package]").expect("marker");

        let mut projects = vec![project("moving", &old)];
        let repairs = vec![Repair::Relocate {
            id: "moving".to_owned(),
            path: new.clone(),
        }];
        let applied = apply_repairs(&mut projects, &prepare_repairs(&repairs));

        assert_eq!(applied, 1);
        assert_eq!(projects[0].path, new);
        assert!(
            projects[0].git.is_some(),
            "the new location is a repository"
        );
        assert_eq!(
            projects[0].kind,
            Kind::Rust,
            "the new location's kind is detected"
        );
    }

    #[test]
    fn fix_session_refuses_duplicate_targets_in_one_session() {
        let dir = private_dir();
        let shared = dir.path().join("shared");
        let second = dir.path().join("second");
        fs::create_dir_all(&shared).expect("create shared");
        fs::create_dir_all(&second).expect("create second");
        let projects = [
            project("one", &dir.path().join("missing-one")),
            project("two", &dir.path().join("missing-two")),
        ];
        let input_text = format!(
            "{}\n{}\n{}\n",
            shared.display(),
            shared.display(),
            second.display()
        );
        let mut input = Cursor::new(input_text);
        let mut output = Vec::new();
        let repairs = fix_session(&projects, None, &mut input, &mut output).expect("session");
        assert_eq!(repairs.len(), 2);
        let log = String::from_utf8(output).expect("utf-8");
        assert!(log.contains("already uses this path"), "{log}");
    }

    #[test]
    fn inspect_reports_relative_paths_and_invalid_env_keys() {
        let dir = private_dir();
        let ok = dir.path().join("ok");
        fs::create_dir_all(&ok).unwrap();
        let mut rel = project("rel", Path::new(".."));
        rel.env.insert("BAD NAME".to_owned(), "1".to_owned());

        let report = inspect(dir.path(), &[rel]);
        assert!(
            report.issues.contains(&Issue::RelativePath {
                name: "rel".to_owned(),
                path: PathBuf::from(".."),
            }),
            "{:?}",
            report.issues
        );
        assert!(
            report.issues.contains(&Issue::InvalidEnvKey {
                project: "rel".to_owned(),
                key: "BAD NAME".to_owned(),
            }),
            "{:?}",
            report.issues
        );
    }

    #[cfg(unix)]
    #[test]
    fn inspect_checks_visits_permissions_sidecar_symlinks_and_owner_write_bit() {
        use std::os::unix::fs::PermissionsExt;

        let dir = private_dir();
        let visits = crate::hook::file_path(dir.path());
        let visits_lock = crate::hook::lock_path(dir.path());
        fs::write(&visits, "{}").unwrap();
        fs::write(&visits_lock, "").unwrap();
        fs::set_permissions(&visits, fs::Permissions::from_mode(0o644)).unwrap();
        fs::set_permissions(&visits_lock, fs::Permissions::from_mode(0o644)).unwrap();

        let target = dir.path().join("real");
        fs::write(&target, "").unwrap();
        let db = paths::sqlite_file(dir.path());
        let mut wal = db.as_os_str().to_os_string();
        wal.push("-wal");
        let wal = PathBuf::from(wal);
        std::os::unix::fs::symlink(&target, &wal).unwrap();
        std::os::unix::fs::symlink(&target, &db).unwrap();

        let report = inspect(dir.path(), &[]);
        assert!(
            report.issues.contains(&Issue::VisitsPermissions {
                path: visits,
                mode: 0o644,
            }),
            "{:?}",
            report.issues
        );
        assert!(
            report.issues.contains(&Issue::VisitsPermissions {
                path: visits_lock,
                mode: 0o644,
            }),
            "{:?}",
            report.issues
        );
        assert!(
            report.issues.contains(&Issue::SymlinkedFile(wal.clone())),
            "{:?}",
            report.issues
        );
        assert!(
            !report.issues.contains(&Issue::StrayFile(wal)),
            "symlinked sidecar must not double-report as stray: {:?}",
            report.issues
        );
        assert!(
            !report
                .issues
                .iter()
                .any(|issue| matches!(issue, Issue::IndexPermissions { .. })),
            "symlinked index must not double-report permissions: {:?}",
            report.issues
        );

        // Mode 0o575 lacks owner write even though group has write.
        let dir2 = private_dir();
        let sub = dir2.path().join("ro");
        fs::create_dir(&sub).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o575)).unwrap();
        let report2 = inspect(&sub, &[]);
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            report2.issues.contains(&Issue::DataDirNotWritable(sub)),
            "{:?}",
            report2.issues
        );
    }
}
