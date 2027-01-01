use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::Command as Cmd;
use predicates::prelude::*;
use tempfile::TempDir;

struct Sandbox {
    /// Keeps the temporary directory alive; build paths from `root` instead.
    _tempdir: TempDir,
    /// Canonical form of the temp root. The CLI canonicalizes stored paths,
    /// so `HOME` and every expectation have to match that form.
    root: PathBuf,
    projects: PathBuf,
    data: PathBuf,
    config_path: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let root = canonical_path(tempdir.path());
        let projects = root.join("projects");
        fs::create_dir_all(&projects).expect("create projects dir");
        let data = root.join("data");
        let config_path = root.join("overdosecd-config.toml");
        Self {
            _tempdir: tempdir,
            root,
            projects,
            data,
            config_path,
        }
    }

    fn project(&self, name: &str) -> PathBuf {
        let path = self.projects.join(name);
        fs::create_dir_all(&path).expect("create project dir");
        path
    }

    /// The index file: SQLite is the only backend since 0.3.0.
    fn index_file(&self) -> PathBuf {
        self.data.join("projects.db")
    }

    fn cmd(&self) -> Cmd {
        Cmd::from_std(self.std_cmd())
    }

    /// The command in a fresh session: no controlling terminal, so `/dev/tty`
    /// is unavailable even when the suite runs in a terminal.
    #[cfg(unix)]
    fn ttyless_cmd(&self) -> Cmd {
        use std::os::unix::process::CommandExt;

        let mut raw = self.std_cmd();
        unsafe {
            raw.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        Cmd::from_std(raw)
    }

    /// The raw command with the sandbox environment applied, for tests that
    /// spawn the binary without assert_cmd helpers.
    fn std_cmd(&self) -> std::process::Command {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_overdosecd"));
        command
            // A real user's environment must not change test behavior.
            .env_remove("OVERDOSECD_CONFIG")
            .env_remove("OVERDOSECD_COLOR")
            .env_remove("OVERDOSECD_THEME")
            .env("OVERDOSECD_DATA_DIR", &self.data)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("NO_COLOR", "1");
        // Once a test writes a config file, every command reads it through
        // `OVERDOSECD_CONFIG` so the platform path is never consulted.
        if self.config_path.exists() {
            command.env("OVERDOSECD_CONFIG", &self.config_path);
        }
        command
    }

    /// A `bash`/`zsh` shell with the sandbox environment applied and the
    /// host's overdosecd overrides scrubbed.
    fn shell_cmd(&self, shell: &str, path_env: &str) -> std::process::Command {
        let mut command = std::process::Command::new(shell);
        command
            .env("PATH", path_env)
            .env("HOME", &self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("OVERDOSECD_DATA_DIR", &self.data)
            .env("NO_COLOR", "1")
            .env_remove("OVERDOSECD_CONFIG")
            .env_remove("OVERDOSECD_COLOR")
            .env_remove("OVERDOSECD_THEME");
        if self.config_path.exists() {
            command.env("OVERDOSECD_CONFIG", &self.config_path);
        }
        command
    }

    /// Writes the sandbox config file and returns its path, meant to be passed
    /// via `OVERDOSECD_CONFIG` so the test does not depend on platform config
    /// paths.
    fn write_config(&self, body: &str) -> PathBuf {
        fs::write(&self.config_path, body).expect("write config file");
        self.config_path.clone()
    }

    fn add(&self, path: &Path) -> &Self {
        self.cmd().arg("add").arg(path).assert().success();
        self
    }

    fn canonical(&self, path: &Path) -> String {
        canonical_path(path).display().to_string()
    }

    /// Backdates a project's `last_used_at` in the database, so `--since`
    /// windows can be tested without waiting.
    fn age_last_used(&self, name: &str, ago: chrono::Duration) {
        let when = chrono::Utc::now() - ago;
        let when = when.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
        let conn = rusqlite::Connection::open(self.index_file()).expect("open database");
        conn.execute(
            "UPDATE projects SET last_used_at = ?1 WHERE name = ?2",
            rusqlite::params![when, name],
        )
        .expect("age the project");
    }
}

/// Resolves a path the way the CLI's `project::normalize` does: symlinks
/// resolved.
fn canonical_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).expect("canonicalize")
}

/// Whether `shell` can be spawned here. The CI test runner has bash but no
/// zsh; zsh-specific tests run on machines that have it and skip otherwise.
fn has_shell(shell: &str) -> bool {
    std::process::Command::new(shell)
        .arg("-c")
        .arg("true")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// The `~`-shortened form the CLI prints for a path under the sandbox home:
/// `~/` plus the relative path with platform separators (the CLI's
/// `shorten_home` always prefixes `~/`, then displays the rest natively).
fn shortened(relative: &str) -> String {
    format!("~/{}", relative.replace('/', std::path::MAIN_SEPARATOR_STR))
}

#[test]
fn add_list_goto_info_remove_round_trip() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("overdosecd");
        let canonical = sandbox.canonical(&project);

        sandbox
            .cmd()
            .arg("add")
            .arg(&project)
            .assert()
            .success()
            .stdout(predicate::str::contains("added `overdosecd`"));

        sandbox.cmd().arg("list").assert().success().stdout(
            predicate::str::contains("overdosecd")
                .and(predicate::str::contains(shortened("projects/overdosecd"))),
        );

        sandbox
            .cmd()
            .args(["goto", "overdosecd"])
            .assert()
            .success()
            .stdout(format!("{canonical}\n"));

        sandbox
            .cmd()
            .args(["info", "over"])
            .assert()
            .success()
            .stdout(predicate::str::contains("name:      overdosecd"));

        sandbox
            .cmd()
            .args(["remove", "overdosecd", "--yes"])
            .assert()
            .success()
            .stdout(predicate::str::contains("removed `overdosecd`"));

        sandbox
            .cmd()
            .arg("list")
            .assert()
            .success()
            .stdout(predicate::str::contains("no projects yet"));
    }
}

#[test]
fn add_without_path_uses_current_directory() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("cwd-project");

        sandbox
            .cmd()
            .current_dir(&project)
            .arg("add")
            .assert()
            .success();

        sandbox
            .cmd()
            .args(["goto", "cwd-project"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&project)));
    }
}

#[test]
fn add_expands_tilde_and_defaults_name() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("tilde-project");

        sandbox
            .cmd()
            .args(["add", "~/projects/tilde-project"])
            .assert()
            .success()
            .stdout(predicate::str::contains("added `tilde-project`"));

        sandbox
            .cmd()
            .args(["goto", "tilde-project"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&project)));
    }
}

#[test]
fn add_accepts_name_alias_and_tag() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("real-directory");

        sandbox
            .cmd()
            .arg("add")
            .arg(&project)
            .args(["--name", "over", "--alias", "w", "--tag", "rust"])
            .assert()
            .success();

        sandbox
            .cmd()
            .args(["goto", "w"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&project)));

        sandbox
            .cmd()
            .args(["goto", "rust"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&project)));

        sandbox
            .cmd()
            .args(["info", "over"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("aliases:   w")
                    .and(predicate::str::contains("tags:      rust")),
            );
    }
}

#[test]
fn adding_a_missing_directory_fails() {
    {
        let sandbox = Sandbox::new();

        let missing = sandbox.root.join("not-here");

        sandbox
            .cmd()
            .arg("add")
            .arg(&missing)
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains("directory does not exist"));
    }
}

#[test]
fn duplicate_path_is_rejected_unless_forced() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("overdosecd");
        sandbox.add(&project);

        sandbox
            .cmd()
            .arg("add")
            .arg(&project)
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains("already indexed as `overdosecd`"));

        sandbox
            .cmd()
            .arg("add")
            .arg(&project)
            .args(["--force", "--name", "over-renamed"])
            .assert()
            .success()
            .stdout(predicate::str::contains("updated `over-renamed`"));

        sandbox
            .cmd()
            .args(["goto", "over-renamed"])
            .assert()
            .success();
    }
}

#[test]
fn ambiguous_query_lists_candidates_with_exit_1() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("app-one"));
        sandbox.add(&sandbox.project("app-two"));

        sandbox
            .cmd()
            .args(["goto", "app"])
            .assert()
            .failure()
            .code(1)
            .stderr(
                predicate::str::contains("multiple projects matched query: app")
                    .and(predicate::str::contains("app-one"))
                    .and(predicate::str::contains("app-two"))
                    .and(predicate::str::contains("name prefix"))
                    .and(predicate::str::contains(shortened("projects/app-one"))),
            );
    }
}

#[test]
fn unknown_query_fails_with_exit_1() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));

        sandbox
            .cmd()
            .args(["goto", "qqqqzz"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains("no project matched query: qqqqzz"));
    }
}

#[test]
fn exact_name_wins_over_prefix() {
    {
        let sandbox = Sandbox::new();

        let exact = sandbox.project("over");
        sandbox.add(&exact);
        sandbox.add(&sandbox.project("overdosecd"));

        sandbox
            .cmd()
            .args(["goto", "over"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&exact)));
    }
}

#[test]
fn goto_reports_missing_directory() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("vanishing");
        sandbox.add(&project);
        fs::remove_dir_all(&project).expect("remove project dir");

        sandbox
            .cmd()
            .args(["goto", "vanishing"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains("directory no longer exists"));
    }
}

#[test]
fn list_hides_missing_directories_unless_all() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("vanishing");
        sandbox.add(&project);
        fs::remove_dir_all(&project).expect("remove project dir");

        sandbox
            .cmd()
            .arg("list")
            .assert()
            .success()
            .stdout(predicate::str::contains("no projects yet"));

        sandbox
            .cmd()
            .args(["list", "--all"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("vanishing")
                    .and(predicate::str::contains("directory missing")),
            );
    }
}

#[test]
fn list_json_contains_version_and_projects() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));

        let output = sandbox.cmd().args(["list", "--json"]).output().unwrap();
        assert!(output.status.success());

        let value: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
        assert_eq!(value["version"], 1);
        let projects = value["projects"].as_array().expect("projects array");
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0]["name"], "overdosecd");
        assert!(projects[0]["path"].is_string());
        assert!(projects[0]["aliases"].is_array());
    }
}

#[test]
fn piped_list_is_never_truncated() {
    let sandbox = Sandbox::new();
    let name = "a-directory-with-a-quite-long-name-so-the-table-would-not-fit-a-narrow-terminal";
    sandbox.add(&sandbox.project(name));

    // Not a tty: the full path survives, so scripts keep their data.
    sandbox
        .cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains(name).and(predicate::str::contains("…").not()));
}

#[test]
fn list_since_filters_by_last_used() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("ancient"));
        sandbox.add(&sandbox.project("fresh"));
        sandbox.cmd().args(["goto", "ancient"]).assert().success();
        sandbox.cmd().args(["goto", "fresh"]).assert().success();

        sandbox.age_last_used("ancient", chrono::Duration::days(10));

        sandbox
            .cmd()
            .args(["list", "--since", "7d"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("fresh").and(predicate::str::contains("ancient").not()),
            );

        sandbox
            .cmd()
            .args(["list", "--since", "30d"])
            .assert()
            .success()
            .stdout(predicate::str::contains("fresh").and(predicate::str::contains("ancient")));

        sandbox
            .cmd()
            .args(["list", "--since", "2020-01-01"])
            .assert()
            .success()
            .stdout(predicate::str::contains("ancient"));
    }
}

#[test]
fn list_since_without_matches_prints_its_own_message() {
    {
        let sandbox = Sandbox::new();

        // Indexed but never jumped to: excluded by any window.
        sandbox.add(&sandbox.project("overdosecd"));

        sandbox
            .cmd()
            .args(["list", "--since", "7d"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("no projects jumped to since 7d")
                    .and(predicate::str::contains("overdosecd").not()),
            );
    }
}

#[test]
fn list_since_rejects_garbage() {
    let sandbox = Sandbox::new();

    sandbox
        .cmd()
        .args(["list", "--since", "7x"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("invalid --since value"));
}

#[cfg(unix)]
#[test]
fn add_rejects_a_path_containing_a_newline() {
    let sandbox = Sandbox::new();
    let project = sandbox.projects.join("bad\nname");
    fs::create_dir_all(&project).expect("create project dir");

    sandbox
        .cmd()
        .arg("add")
        .arg(&project)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "must not contain control or invisible characters",
        ));

    // An escape sequence is a control character too: the terminal must
    // never be fed one.
    let project = sandbox.projects.join("bad\u{1b}]0;name");
    fs::create_dir_all(&project).expect("create project dir");

    sandbox
        .cmd()
        .arg("add")
        .arg(&project)
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "must not contain control or invisible characters",
        ));

    sandbox
        .cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("no projects yet"));
}

#[test]
fn add_rejects_newline_names_aliases_and_tags() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("guarded");

    sandbox
        .cmd()
        .arg("add")
        .arg(&project)
        .args(["--name", "bad\nname"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "must not contain control or invisible characters",
        ));

    sandbox
        .cmd()
        .arg("add")
        .arg(&project)
        .args(["--alias", "bad\u{1b}alias"])
        .assert()
        .failure()
        .code(1);

    sandbox
        .cmd()
        .arg("add")
        .arg(&project)
        .args(["--tag", "bad\ntag"])
        .assert()
        .failure()
        .code(1);

    // The failed adds indexed nothing.
    sandbox
        .cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("no projects yet"));
}

#[test]
fn mutations_reject_control_characters() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("guarded"));

    sandbox
        .cmd()
        .args(["rename", "guarded", "bad\nname"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "must not contain control or invisible characters",
        ));

    sandbox
        .cmd()
        .args(["rename", "guarded", "bad\u{1b}name"])
        .assert()
        .failure()
        .code(1);

    sandbox
        .cmd()
        .args(["alias", "add", "guarded", "bad\nalias"])
        .assert()
        .failure()
        .code(1);

    sandbox
        .cmd()
        .args(["tag", "add", "guarded", "bad\ntag"])
        .assert()
        .failure()
        .code(1);

    // Nothing changed.
    sandbox
        .cmd()
        .args(["info", "guarded"])
        .assert()
        .success()
        .stdout(predicate::str::contains("name:      guarded"));
}

#[test]
fn debug_flag_lists_candidates_on_stderr() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("overdosecd");
    sandbox.add(&project);
    let canonical = sandbox.canonical(&project);

    sandbox
        .cmd()
        .args(["--debug", "goto", "over"])
        .assert()
        .success()
        .stdout(format!("{canonical}\n"))
        .stderr(
            predicate::str::contains("debug: 1 candidate for `over`")
                .and(predicate::str::contains("name prefix, score")),
        );
}

#[test]
fn debug_flag_explains_no_matches_and_ambiguity() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("app-one"));
    sandbox.add(&sandbox.project("app-two"));

    sandbox
        .cmd()
        .args(["--debug", "info", "app"])
        .assert()
        .code(1)
        .stderr(
            predicate::str::contains("debug: 2 candidates for `app`")
                .and(predicate::str::contains("multiple projects matched")),
        );

    sandbox
        .cmd()
        .args(["--debug", "goto", "qqqq"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("debug: no candidates for `qqqq`"));
}

#[test]
fn completions_prints_a_script_for_every_shell() {
    {
        let sandbox = Sandbox::new();

        sandbox
            .cmd()
            .args(["completions", "bash"])
            .assert()
            .success()
            .stdout(predicate::str::contains("_overdosecd"));

        sandbox
            .cmd()
            .args(["completions", "zsh"])
            .assert()
            .success()
            .stdout(predicate::str::contains("#compdef overdosecd"));

        sandbox
            .cmd()
            .args(["completions", "fish"])
            .assert()
            .success()
            .stdout(predicate::str::contains("complete -c overdosecd"));

        sandbox
            .cmd()
            .args(["completions", "powershell"])
            .assert()
            .failure()
            .code(2);
    }
}

#[test]
fn complete_lists_jump_candidates() {
    {
        let sandbox = Sandbox::new();

        let overdosecd = sandbox.project("overdosecd");
        let notes = sandbox.project("notes");
        sandbox
            .cmd()
            .arg("add")
            .arg(&overdosecd)
            .args(["--alias", "over-alias"])
            .assert()
            .success();
        sandbox
            .cmd()
            .arg("add")
            .arg(&notes)
            .args(["--tag", "writing"])
            .assert()
            .success();

        // An empty prefix lists every name, alias, and tag.
        sandbox.cmd().arg("complete").assert().success().stdout(
            predicate::str::contains("notes")
                .and(predicate::str::contains("over-alias"))
                .and(predicate::str::contains("overdosecd"))
                .and(predicate::str::contains("writing")),
        );

        // Prefix filtering is case-insensitive and sorted.
        sandbox
            .cmd()
            .args(["complete", "OVER"])
            .assert()
            .success()
            .stdout("over-alias\noverdosecd\n");

        // The helper stays hidden from the documented command list.
        sandbox.cmd().arg("--help").assert().success().stdout(
            predicate::str::contains("completions")
                .and(predicate::str::contains("\n  complete ").not()),
        );
    }
}

#[test]
fn remove_without_yes_requires_a_terminal() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    sandbox
        .cmd()
        .args(["remove", "overdosecd"])
        .write_stdin("")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("refusing to remove"));

    // The project is still there.
    sandbox
        .cmd()
        .args(["goto", "overdosecd"])
        .assert()
        .success();
}

#[test]
fn corrupt_index_is_quarantined_with_exit_3() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).expect("create data dir");
    fs::write(sandbox.data.join("projects.json"), "{ not json").expect("write corrupt file");

    sandbox
        .cmd()
        .arg("list")
        .assert()
        .failure()
        .code(3)
        .stderr(predicate::str::contains("moved to"));

    let backups: Vec<_> = fs::read_dir(&sandbox.data)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains("corrupt"))
        .collect();
    assert_eq!(
        backups.len(),
        1,
        "expected a quarantine backup: {backups:?}"
    );
}

#[test]
fn paths_with_spaces_and_unicode_work() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("spacey café");

        sandbox.add(&project);

        sandbox
            .cmd()
            .args(["goto", "spacey café"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&project)));
    }
}

#[cfg(unix)]
#[test]
fn symlinked_directory_is_stored_canonically() {
    {
        let sandbox = Sandbox::new();

        let real = sandbox.project("real-project");
        let link = sandbox.root.join("link-project");
        std::os::unix::fs::symlink(&real, &link).expect("create symlink");

        sandbox.add(&link);

        sandbox
            .cmd()
            .args(["goto", "real-project"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&real)));
    }
}

#[test]
fn init_prints_a_wrapper_for_every_shell() {
    let sandbox = Sandbox::new();
    for (shell, needle) in [
        ("bash", "ocd()"),
        ("zsh", "ocd()"),
        ("fish", "function ocd"),
    ] {
        sandbox
            .cmd()
            .args(["init", shell])
            .assert()
            .success()
            .stdout(
                predicate::str::contains(needle)
                    .and(predicate::str::contains("command overdosecd"))
                    .and(predicate::str::contains("add")),
            );
    }
}

#[test]
fn data_dir_flag_overrides_the_environment() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("overdosecd");
        let other_data = sandbox.root.join("flag-data");

        sandbox
            .cmd()
            .arg("--data-dir")
            .arg(&other_data)
            .arg("add")
            .arg(&project)
            .assert()
            .success();

        assert!(
            other_data.join("projects.db").exists(),
            "the flagged data directory should hold the index"
        );
        assert!(
            !sandbox.data.join("projects.db").exists(),
            "the environment path should not be written"
        );
    }
}

#[test]
fn goto_records_usage() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));

        sandbox
            .cmd()
            .args(["goto", "overdosecd"])
            .assert()
            .success();
        sandbox
            .cmd()
            .args(["goto", "overdosecd"])
            .assert()
            .success();

        let output = sandbox.cmd().args(["list", "--json"]).output().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let project = &value["projects"][0];
        assert_eq!(project["use_count"], 2);
        assert!(!project["last_used_at"].is_null());

        sandbox
            .cmd()
            .args(["info", "overdosecd"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("last used: just now")
                    .and(predicate::str::contains("uses:      2")),
            );
    }
}

#[test]
fn goto_no_track_leaves_stats_alone() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));

        sandbox
            .cmd()
            .args(["goto", "overdosecd", "--no-track"])
            .assert()
            .success();

        let output = sandbox.cmd().args(["list", "--json"]).output().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["projects"][0]["use_count"], 0);
        assert!(value["projects"][0]["last_used_at"].is_null());
    }
}

#[test]
fn jumps_reorder_the_default_list_view() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("alpha"));
        sandbox.add(&sandbox.project("bravo"));

        sandbox.cmd().args(["goto", "bravo"]).assert().success();

        let output = sandbox.cmd().arg("list").output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let alpha = text.find("alpha").expect("alpha row");
        let bravo = text.find("bravo").expect("bravo row");
        assert!(
            bravo < alpha,
            "bravo should sort first after a jump:\n{text}"
        );
    }
}

#[test]
fn empty_index_points_at_add() {
    {
        let sandbox = Sandbox::new();

        sandbox
            .cmd()
            .args(["goto", "anything"])
            .assert()
            .failure()
            .code(1)
            .stderr(
                predicate::str::contains("no projects indexed yet")
                    .and(predicate::str::contains("overdosecd add")),
            );
    }
}

/// A held write transaction allows reads (a jump still prints its path) but
/// blocks writers for the same ~500 ms window before the timeout.
#[test]
fn a_held_lock_allows_a_jump_but_blocks_writes() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("overdosecd");
    sandbox.add(&project);

    let held = rusqlite::Connection::open(sandbox.index_file()).expect("open database");
    held.execute_batch("BEGIN IMMEDIATE")
        .expect("hold the write lock");

    assert_reads_pass_writes_time_out(&sandbox, &project);

    held.execute_batch("ROLLBACK").expect("release the lock");
}

/// The shared expectation of the lock tests: the jump passes and warns about
/// the unwritten usage; the write fails with the lock timeout.
fn assert_reads_pass_writes_time_out(sandbox: &Sandbox, project: &Path) {
    sandbox
        .cmd()
        .args(["goto", "overdosecd"])
        .assert()
        .success()
        .stdout(format!("{}\n", sandbox.canonical(project)))
        .stderr(predicate::str::contains("could not record usage"));

    sandbox
        .cmd()
        .arg("add")
        .arg(&sandbox.root)
        .assert()
        .failure()
        .code(3)
        .stderr(predicate::str::contains(
            "timed out waiting for the index lock",
        ));
}

/// A database file that is not SQLite fails loudly instead of reading as an
/// empty index.
#[test]
fn sqlite_corrupt_database_fails_with_exit_3() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).expect("create data dir");
    fs::write(sandbox.index_file(), "definitely not a database").expect("write corrupt file");

    sandbox
        .cmd()
        .arg("list")
        .assert()
        .failure()
        .code(3)
        .stderr(predicate::str::contains("projects.db"));

    sandbox
        .cmd()
        .args(["goto", "anything"])
        .assert()
        .failure()
        .code(3);
}

#[test]
fn sqlite_info_shows_jump_history() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    sandbox
        .cmd()
        .args(["goto", "overdosecd"])
        .assert()
        .success();
    sandbox
        .cmd()
        .args(["goto", "overdosecd"])
        .assert()
        .success();

    sandbox
        .cmd()
        .args(["info", "overdosecd"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("history:   just now, just now")
                .and(predicate::str::contains("uses:      2")),
        );
}

#[test]
fn sqlite_goto_no_track_records_no_history() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    sandbox
        .cmd()
        .args(["goto", "overdosecd", "--no-track"])
        .assert()
        .success();

    sandbox
        .cmd()
        .args(["info", "overdosecd"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("history:")
                .not()
                .and(predicate::str::contains("uses:      0")),
        );
}

#[test]
fn doctor_reports_the_sqlite_schema() {
    let sandbox = Sandbox::new();

    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "storage: sqlite (no database yet)",
        ));

    sandbox.add(&sandbox.project("overdosecd"));

    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .success()
        .stdout(predicate::str::contains("storage: sqlite (schema v3)"));
}

#[test]
fn project_kind_is_detected_and_filtered() {
    {
        let sandbox = Sandbox::new();

        let rust = sandbox.project("engine");
        fs::write(rust.join("Cargo.toml"), "[package]").unwrap();
        let node = sandbox.project("website");
        fs::write(node.join("package.json"), "{}").unwrap();
        sandbox.add(&rust);
        sandbox.add(&node);

        sandbox
            .cmd()
            .args(["info", "engine"])
            .assert()
            .success()
            .stdout(predicate::str::contains("type:      rust"));

        sandbox
            .cmd()
            .args(["list", "--type", "rust"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("engine").and(predicate::str::contains("website").not()),
            );

        sandbox
            .cmd()
            .args(["list", "--type", "go"])
            .assert()
            .success()
            .stdout(predicate::str::contains("no go projects indexed"));

        // Re-detection: a marker appearing after `add` needs a refresh.
        // `rust` outranks the existing `package.json`.
        fs::write(node.join("Cargo.toml"), "[package]").unwrap();
        sandbox
            .cmd()
            .args(["doctor", "--refresh"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "refreshed metadata: 1 of 2 projects updated",
            ));
        sandbox
            .cmd()
            .args(["list", "--type", "rust"])
            .assert()
            .success()
            .stdout(predicate::str::contains("website"));
    }
}

#[test]
fn doctor_reports_stray_sqlite_files() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).expect("create data dir");
    fs::write(sandbox.data.join("projects.db-wal"), "leftover").expect("write stray wal");

    sandbox.cmd().arg("doctor").assert().code(1).stdout(
        predicate::str::contains("stray:").and(predicate::str::contains("projects.db-wal")),
    );
}

#[test]
fn doctor_reports_a_legacy_json_that_was_not_migrated() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("alpha"));

    // A planted legacy index appears next to the populated database: the
    // startup migration refuses it and leaves the file in place.
    let beta = sandbox.project("beta");
    write_json_index(
        &sandbox,
        serde_json::json!([{
            "id": "deadbeef",
            "name": "beta",
            "path": sandbox.canonical(&beta),
            "aliases": [],
            "tags": [],
            "created_at": "2026-09-28T00:00:00Z",
            "last_used_at": null,
            "use_count": 0,
            "pinned": false,
        }]),
    );

    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("legacy:").and(predicate::str::contains("not migrated")));
    assert!(
        sandbox.data.join("projects.json").exists(),
        "doctor must not rewrite the refused legacy file"
    );

    // A strict command surfaces the clash instead of silently ignoring it.
    sandbox
        .cmd()
        .arg("list")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("refusing to overwrite"));
}

#[test]
fn doctor_reports_json_quarantine_files_with_sqlite_active() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    let quarantined = sandbox.data.join("projects.json.corrupt-20260101000000");
    fs::write(&quarantined, "{ not json").expect("write quarantine file");

    sandbox.cmd().arg("doctor").assert().code(1).stdout(
        predicate::str::contains("quarantine:")
            .and(predicate::str::contains("projects.json.corrupt-")),
    );

    assert!(
        quarantined.exists(),
        "doctor must never delete quarantined files"
    );
}

#[cfg(unix)]
#[test]
fn doctor_reports_loose_sqlite_permissions() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    let index = sandbox.data.join("projects.db");

    set_mode(&index, 0o644);
    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("is mode 0644 (expected 0600)"));

    set_mode(&index, 0o600);
    sandbox.cmd().arg("doctor").assert().success();
}

/// Names of the `projects.json.migrated-*` backups in the sandbox data dir.
fn migrate_backups(sandbox: &Sandbox) -> Vec<String> {
    fs::read_dir(&sandbox.data)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.starts_with("projects.json.migrated-"))
                .collect()
        })
        .unwrap_or_default()
}

/// The exact bytes zoxide writes to `db.zo`: bincode 1.x's legacy (fixint,
/// little-endian) encoding of a `u32` format version followed by the entries.
fn write_zoxide_fixture(dir: &Path, entries: &[(&Path, f64, u64)]) {
    #[derive(serde::Serialize)]
    struct ZDir {
        path: String,
        rank: f64,
        last_accessed: u64,
    }
    let dirs: Vec<ZDir> = entries
        .iter()
        .map(|(path, rank, last_accessed)| ZDir {
            path: path.to_string_lossy().into_owned(),
            rank: *rank,
            last_accessed: *last_accessed,
        })
        .collect();
    let mut bytes = Vec::new();
    bincode::serialize_into(&mut bytes, &3u32).expect("version");
    bincode::serialize_into(&mut bytes, &dirs).expect("entries");
    fs::create_dir_all(dir).expect("create store dir");
    fs::write(dir.join("db.zo"), bytes).expect("write db.zo");
}

#[test]
fn import_zoxide_lands_counters_and_timestamps() {
    {
        let sandbox = Sandbox::new();

        let store = sandbox.root.join("zoxide-store");
        let one = PathBuf::from(sandbox.canonical(&sandbox.project("one")));
        let two = PathBuf::from(sandbox.canonical(&sandbox.project("two")));
        write_zoxide_fixture(&store, &[(&one, 12.0, 1_700_000_000), (&two, 3.0, 0)]);

        sandbox
            .cmd()
            .env("_ZO_DATA_DIR", &store)
            .args(["import", "zoxide"])
            .assert()
            .success()
            .stdout(predicate::str::contains("imported 2 projects"));

        sandbox
            .cmd()
            .args(["list", "--json"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("\"use_count\": 12")
                    .and(predicate::str::contains("2023-11-14")),
            );
    }
}

#[test]
fn import_is_idempotent() {
    {
        let sandbox = Sandbox::new();

        let store = sandbox.root.join("zoxide-store");
        let one = PathBuf::from(sandbox.canonical(&sandbox.project("one")));
        write_zoxide_fixture(&store, &[(&one, 5.0, 0)]);

        sandbox
            .cmd()
            .env("_ZO_DATA_DIR", &store)
            .args(["import", "zoxide"])
            .assert()
            .success();
        sandbox
            .cmd()
            .env("_ZO_DATA_DIR", &store)
            .args(["import", "zoxide"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("nothing to import")
                    .and(predicate::str::contains("1 already indexed")),
            );

        // The counters from the first run are untouched.
        sandbox
            .cmd()
            .args(["list", "--json"])
            .assert()
            .success()
            .stdout(predicate::str::contains("\"use_count\": 5"));
    }
}

#[test]
fn import_dry_run_matches_the_list_it_would_produce() {
    {
        let sandbox = Sandbox::new();

        let store = sandbox.root.join("zoxide-store");
        let one = PathBuf::from(sandbox.canonical(&sandbox.project("one")));
        let two = PathBuf::from(sandbox.canonical(&sandbox.project("two")));
        write_zoxide_fixture(&store, &[(&one, 7.0, 1_700_000_000), (&two, 2.0, 0)]);

        let dry = sandbox
            .cmd()
            .env("_ZO_DATA_DIR", &store)
            .args(["import", "zoxide", "--dry-run"])
            .assert()
            .success();
        let dry_stdout = String::from_utf8(dry.get_output().stdout.clone()).expect("utf-8");
        assert!(
            dry_stdout.contains("dry run: would import 2 projects"),
            "{dry_stdout}"
        );

        // Nothing was written by the dry run.
        sandbox
            .cmd()
            .args(["list"])
            .assert()
            .success()
            .stdout(predicate::str::contains("no projects yet"));

        sandbox
            .cmd()
            .env("_ZO_DATA_DIR", &store)
            .args(["import", "zoxide"])
            .assert()
            .success();
        let list = sandbox.cmd().args(["list"]).assert().success();
        let list_stdout = String::from_utf8(list.get_output().stdout.clone()).expect("utf-8");
        assert!(
            dry_stdout.starts_with(&list_stdout),
            "dry run:\n{dry_stdout}\nlist:\n{list_stdout}"
        );
    }
}

#[test]
fn import_autojump_reports_blacklist_missing_and_malformed() {
    {
        let sandbox = Sandbox::new();

        let store = sandbox.root.join("autojump-store");
        fs::create_dir_all(&store).expect("create store dir");
        let one = PathBuf::from(sandbox.canonical(&sandbox.project("one")));
        let text = format!(
            "9\t{}\n-1\t/tmp/blacklisted\n2\t{}\nnot-a-line\n",
            one.display(),
            sandbox.root.join("never-exists").display()
        );
        fs::write(store.join("autojump.txt"), text).expect("write autojump.txt");

        sandbox
            .cmd()
            .env("AUTOJUMP_DATA_DIR", &store)
            .args(["import", "autojump"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("imported 1 project")
                    .and(predicate::str::contains("1 missing"))
                    .and(predicate::str::contains("1 excluded"))
                    .and(predicate::str::contains("1 malformed")),
            );
    }
}

#[cfg(unix)]
#[test]
fn import_zshz_keeps_pipes_in_paths() {
    {
        let sandbox = Sandbox::new();

        let dir = sandbox.projects.join("we|ird");
        fs::create_dir_all(&dir).expect("create project dir");
        let canonical = PathBuf::from(sandbox.canonical(&dir));
        let data = sandbox.root.join("z-data");
        fs::write(&data, format!("{}|4.7|1700000000\n", canonical.display()))
            .expect("write z data");

        sandbox
            .cmd()
            .env("ZSHZ_DATA", &data)
            .args(["import", "zsh-z"])
            .assert()
            .success()
            .stdout(predicate::str::contains("imported 1 project"));
        sandbox
            .cmd()
            .args(["list", "--json"])
            .assert()
            .success()
            .stdout(predicate::str::contains("we|ird"));
    }
}

#[test]
fn import_missing_source_names_the_path() {
    // JSON-only on purpose: the source lookup fails before any store is read.
    let sandbox = Sandbox::new();
    sandbox
        .cmd()
        .env("_ZO_DATA_DIR", sandbox.root.join("nope"))
        .args(["import", "zoxide"])
        .assert()
        .code(1)
        .stderr(
            predicate::str::contains("cannot import from")
                .and(predicate::str::contains("db.zo"))
                .and(predicate::str::contains("not found")),
        );
}

#[test]
fn hook_records_a_cd_into_an_indexed_project() {
    {
        let sandbox = Sandbox::new();

        let config = sandbox.write_config("[general]\nhook = true\n");
        let project = sandbox.project("alpha");
        sandbox.add(&project);

        sandbox
            .cmd()
            .env("OVERDOSECD_CONFIG", &config)
            .current_dir(&project)
            .arg("hook")
            .assert()
            .success()
            .stdout("")
            .stderr("");

        sandbox
            .cmd()
            .args(["list", "--json"])
            .assert()
            .success()
            .stdout(predicate::str::contains("\"use_count\": 1"));
        // No hint state is written when the directory is indexed.
        assert!(!sandbox.data.join("hook-visits.json").exists());
    }
}

#[test]
fn hook_is_silent_when_disabled() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("alpha");
        sandbox.add(&project);

        sandbox
            .cmd()
            .current_dir(&project)
            .arg("hook")
            .assert()
            .success()
            .stdout("")
            .stderr("");
        assert!(!sandbox.data.join("hook-visits.json").exists());
    }
}

#[test]
fn hook_hints_after_three_visits_and_then_cools_down() {
    {
        let sandbox = Sandbox::new();

        let config = sandbox.write_config("[general]\nhook = true\nhint = true\n");
        let dir = sandbox.root.join("frequented");
        fs::create_dir_all(&dir).expect("create dir");

        for _ in 0..2 {
            sandbox
                .cmd()
                .env("OVERDOSECD_CONFIG", &config)
                .current_dir(&dir)
                .arg("hook")
                .assert()
                .success()
                .stderr("");
        }
        sandbox
            .cmd()
            .env("OVERDOSECD_CONFIG", &config)
            .current_dir(&dir)
            .arg("hook")
            .assert()
            .success()
            .stderr(
                predicate::str::contains("3 visits")
                    .and(predicate::str::contains("is not indexed"))
                    .and(predicate::str::contains("ocd add")),
            );
        // The cooldown keeps the next visits quiet.
        sandbox
            .cmd()
            .env("OVERDOSECD_CONFIG", &config)
            .current_dir(&dir)
            .arg("hook")
            .assert()
            .success()
            .stderr("");
        assert!(sandbox.data.join("hook-visits.json").exists());
    }
}

#[test]
fn hook_never_fails_a_cd() {
    // The index is hand-broken to prove the hook stays successful when it
    // cannot be read.
    let sandbox = Sandbox::new();
    let config = sandbox.write_config("[general]\nhook = true\n");
    fs::create_dir_all(&sandbox.data).expect("create data dir");
    fs::write(sandbox.index_file(), "definitely not a database").expect("write");
    let dir = sandbox.project("alpha");

    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .current_dir(&dir)
        .arg("hook")
        .assert()
        .success()
        .stdout("")
        .stderr(predicate::str::contains("cd hook could not read the index"));
}

#[test]
fn init_installs_the_hook_only_when_enabled() {
    let sandbox = Sandbox::new();
    sandbox
        .cmd()
        .args(["init", "bash"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("builtin cd -- \"$target\"")
                .and(predicate::str::contains("overdosecd hook").not()),
        );

    let config = sandbox.write_config("[general]\nhook = true\n");
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .args(["init", "bash"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("builtin cd \"$@\"")
                .and(predicate::str::contains("command overdosecd hook")),
        );
}

#[test]
fn goto_multi_term_requires_every_word() {
    let sandbox = Sandbox::new();
    let rust = sandbox.project("rust-tools");
    let web = sandbox.project("web-scratch");
    sandbox.add(&rust);
    sandbox.add(&web);

    sandbox
        .cmd()
        .args(["goto", "rust", "web"])
        .assert()
        .failure()
        .code(1);

    let both = sandbox.project("rust-web-app");
    sandbox.add(&both);
    sandbox
        .cmd()
        .args(["goto", "rust", "web"])
        .assert()
        .success()
        .stdout(format!("{}\n", sandbox.canonical(&both)));
}

#[test]
fn debug_multi_term_lists_each_word() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("rust-web-app");
    sandbox.add(&project);

    sandbox
        .cmd()
        .args(["--debug", "goto", "rust", "web"])
        .assert()
        .success()
        .stderr(predicate::str::contains("`rust` ->").and(predicate::str::contains("`web` ->")));
}

#[test]
fn mutations_accept_multiple_words() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("rust-web-app");
        sandbox.add(&project);

        sandbox
            .cmd()
            .args(["pin", "rust", "web"])
            .assert()
            .success()
            .stdout(predicate::str::contains("pinned `rust-web-app`"));
        sandbox
            .cmd()
            .args(["info", "rust", "web"])
            .assert()
            .success()
            .stdout(predicate::str::contains("name:      rust-web-app"));
    }
}

#[test]
fn scan_previews_explicit_roots_and_writes_nothing() {
    let sandbox = Sandbox::new();
    // Seed a real index so the live store is observable: the preview must not
    // touch `projects.db` (the retired JSON alone proves nothing any more).
    sandbox.add(&sandbox.project("seeded"));
    let before = index_bytes(&sandbox);
    let root = sandbox.root.join("tree");
    let project = root.join("proj");
    fs::create_dir_all(&project).expect("create project dir");
    fs::write(project.join("Cargo.toml"), "[package]").expect("write marker");
    fs::create_dir_all(root.join("plain")).expect("create plain dir");
    fs::create_dir_all(root.join("node_modules").join("dep")).expect("create skipped dir");

    sandbox
        .cmd()
        .arg("scan")
        .arg(&root)
        .arg("--max-depth")
        .arg("2")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("proj (project)")
                .and(predicate::str::contains("plain"))
                .and(predicate::str::contains("(1 project-like)"))
                .and(predicate::str::contains("node_modules").not())
                .and(predicate::str::contains("dep").not()),
        );

    // Nothing was written anywhere: the live index is byte-identical, and
    // neither a legacy index nor the cache appeared.
    assert_eq!(
        index_bytes(&sandbox),
        before,
        "scan must not touch the index"
    );
    assert!(!sandbox.data.join("projects.json").exists());
    assert!(!sandbox.data.join("home-dirs.json").exists());
}

/// The live index bytes (database and WAL) for a before/after comparison.
fn index_bytes(sandbox: &Sandbox) -> (Option<Vec<u8>>, Option<Vec<u8>>) {
    let read = |name: &str| fs::read(sandbox.data.join(name)).ok();
    (read("projects.db"), read("projects.db-wal"))
}

#[test]
fn scan_requires_a_target_and_rejects_mixed_modes() {
    let sandbox = Sandbox::new();
    let root = sandbox.project("tree");

    // No target: neither roots nor --home.
    sandbox.cmd().arg("scan").assert().code(2);
    // Roots and the cache mode are exclusive, as are the cache-only flags.
    sandbox
        .cmd()
        .arg("scan")
        .arg(&root)
        .arg("--home")
        .assert()
        .code(2);
    sandbox
        .cmd()
        .arg("scan")
        .arg(&root)
        .arg("--dry-run")
        .assert()
        .code(2);
    // The cache mode keeps working.
    sandbox
        .cmd()
        .args(["scan", "--home", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("would cache"));
}

#[test]
fn scan_reports_a_missing_root() {
    let sandbox = Sandbox::new();
    sandbox
        .cmd()
        .arg("scan")
        .arg(sandbox.root.join("nope"))
        .assert()
        .code(1)
        .stderr(predicate::str::contains("directory does not exist"));
}

#[test]
fn a_legacy_index_migrates_on_the_next_command() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("overdosecd");
    write_json_index(
        &sandbox,
        serde_json::json!([{
            "id": "abc12345",
            "name": "overdosecd",
            "path": sandbox.canonical(&project),
            "aliases": ["w"],
            "tags": ["rust"],
            "created_at": "2026-09-28T00:00:00Z",
            "last_used_at": "2026-09-29T00:00:00Z",
            "use_count": 2,
            "pinned": false,
        }]),
    );

    // The very first command migrates, then serves the query from the
    // database; counters come along, the jump log starts empty.
    sandbox
        .cmd()
        .args(["goto", "w"])
        .assert()
        .success()
        .stdout(format!("{}\n", sandbox.canonical(&project)))
        .stderr(
            predicate::str::contains("migrated 1 project")
                .and(predicate::str::contains("projects.json.migrated-")),
        );

    assert!(!sandbox.data.join("projects.json").exists());
    assert_eq!(migrate_backups(&sandbox).len(), 1);

    sandbox
        .cmd()
        .args(["info", "overdosecd"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("tags:      rust")
                .and(predicate::str::contains("uses:      3")),
        );
}

#[test]
fn an_empty_command_does_not_mention_migration() {
    let sandbox = Sandbox::new();
    sandbox
        .cmd()
        .args(["list"])
        .assert()
        .success()
        .stderr(predicate::str::contains("migrated").not());
}

#[test]
fn a_retired_storage_key_is_reported_and_ignored() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    // A 0.2.0 config keeps loading; doctor points at the stale key.
    let config = sandbox.write_config("[storage]\nbackend = \"sqlite\"\n");
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .args(["goto", "overdosecd"])
        .assert()
        .success();
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(
            predicate::str::contains("[storage] backend").and(predicate::str::contains("ignored")),
        );
}

#[test]
fn migrate_is_idempotent() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("overdosecd");
    write_json_index(
        &sandbox,
        serde_json::json!([{
            "id": "abc12345",
            "name": "overdosecd",
            "path": sandbox.canonical(&project),
            "aliases": [],
            "tags": [],
            "created_at": "2026-09-28T00:00:00Z",
            "last_used_at": null,
            "use_count": 0,
            "pinned": false,
        }]),
    );

    sandbox
        .cmd()
        .args(["list"])
        .assert()
        .success()
        .stderr(predicate::str::contains("migrated 1 project"));

    sandbox
        .cmd()
        .arg("migrate")
        .assert()
        .success()
        .stdout(predicate::str::contains("already migrated"));
}

#[test]
fn migrate_refuses_to_clobber_an_existing_database() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("alpha"));

    // A planted legacy index appears while the database already holds data.
    let beta = sandbox.project("beta");
    write_json_index(
        &sandbox,
        serde_json::json!([{
            "id": "deadbeef",
            "name": "beta",
            "path": sandbox.canonical(&beta),
            "aliases": [],
            "tags": [],
            "created_at": "2026-09-28T00:00:00Z",
            "last_used_at": null,
            "use_count": 0,
            "pinned": false,
        }]),
    );

    sandbox
        .cmd()
        .arg("migrate")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("refusing to overwrite"));

    assert!(
        sandbox.data.join("projects.json").exists(),
        "a refused migration must leave the json in place"
    );

    // The database it refused to overwrite is untouched: once the planted
    // JSON is out of the way, the original project still resolves.
    fs::remove_file(sandbox.data.join("projects.json")).expect("remove the planted index");
    sandbox
        .cmd()
        .args(["goto", "alpha"])
        .assert()
        .success()
        .stdout(format!(
            "{}\n",
            sandbox.canonical(&sandbox.project("alpha"))
        ));
}

#[test]
fn migrate_without_an_index_fails() {
    let sandbox = Sandbox::new();

    sandbox
        .cmd()
        .arg("migrate")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("nothing to migrate"));
}

#[test]
fn migrate_of_a_corrupt_index_fails_with_exit_3() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).expect("create data dir");
    fs::write(sandbox.data.join("projects.json"), "{ not json").expect("write corrupt file");

    sandbox
        .cmd()
        .arg("migrate")
        .assert()
        .failure()
        .code(3)
        .stderr(predicate::str::contains("moved to"));
}

/// Sets Unix permission bits; callers restore them before the tempdir drops.
#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

/// True when the restrictive mode just set had no effect: running as root
/// (or a filesystem that ignores mode bits) would make a chmod-based test
/// assert nothing. Probe with a *write*, not a read: readability survives
/// 0500 for the owner, writability is what these tests take away.
#[cfg(unix)]
fn permissions_are_ignored(path: &Path) -> bool {
    if path.is_dir() {
        let probe = path.join(format!(".write-probe-{}", std::process::id()));
        match fs::write(&probe, b"probe") {
            Ok(()) => {
                let _ = fs::remove_file(&probe);
                true
            }
            Err(_) => false,
        }
    } else {
        fs::OpenOptions::new().write(true).open(path).is_ok()
    }
}

/// Sets a permission mode and restores the original on drop (so a panic
/// cannot leave an unremovable tempdir behind).
#[cfg(unix)]
struct ModeGuard {
    path: PathBuf,
    original: u32,
}

#[cfg(unix)]
impl ModeGuard {
    fn set(path: &Path, mode: u32) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let original = fs::metadata(path).expect("metadata").permissions().mode() & 0o777;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
        Self {
            path: path.to_path_buf(),
            original,
        }
    }
}

#[cfg(unix)]
impl Drop for ModeGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.original));
    }
}

#[cfg(unix)]
#[test]
fn read_only_data_dir_fails_loudly() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("overdosecd");
    sandbox.add(&project);

    let _guard = ModeGuard::set(&sandbox.data, 0o500);
    if permissions_are_ignored(&sandbox.data) {
        return;
    }

    // SQLite's WAL needs write access next to the database, so a read-only
    // data directory now fails reads too instead of degrading to a warning.
    sandbox.cmd().args(["goto", "overdosecd"]).assert().code(3);

    let other = sandbox.project("other");
    sandbox
        .cmd()
        .arg("add")
        .arg(&other)
        .assert()
        .failure()
        .code(3);
}

#[cfg(unix)]
#[test]
fn unreadable_parent_directory_marks_the_project_missing() {
    {
        let sandbox = Sandbox::new();

        let parent = sandbox.root.join("unreadable");
        let project = parent.join("hidden-project");
        fs::create_dir_all(&project).expect("create nested project dir");
        sandbox.add(&project);

        set_mode(&parent, 0o000);
        if permissions_are_ignored(&parent) {
            set_mode(&parent, 0o700);
            return;
        }

        // An unreadable parent makes `exists()` false, so the project is treated
        // exactly like a deleted directory everywhere.
        sandbox
            .cmd()
            .arg("list")
            .assert()
            .success()
            .stdout(predicate::str::contains("no projects yet"));

        sandbox
            .cmd()
            .args(["list", "--all"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("hidden-project")
                    .and(predicate::str::contains("directory missing")),
            );

        sandbox
            .cmd()
            .args(["goto", "hidden-project"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains("directory no longer exists"));

        sandbox
            .cmd()
            .arg("doctor")
            .assert()
            .failure()
            .code(1)
            .stdout(predicate::str::contains("directory no longer exists"));

        set_mode(&parent, 0o700);
    }
}

#[cfg(unix)]
#[test]
fn unreadable_index_fails_with_exit_3() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    let index = sandbox.data.join("projects.db");

    set_mode(&index, 0o000);
    if permissions_are_ignored(&index) {
        set_mode(&index, 0o600);
        return;
    }

    // Nothing can open the index, and quarantine itself needs the file too,
    // so every command reports a storage failure instead of an empty index.
    sandbox.cmd().arg("list").assert().code(3);
    sandbox.cmd().args(["goto", "overdosecd"]).assert().code(3);
    sandbox.cmd().arg("doctor").assert().code(3);

    set_mode(&index, 0o600);
}

#[cfg(unix)]
#[test]
fn unreadable_data_dir_fails_reads_with_exit_3() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    set_mode(&sandbox.data, 0o000);
    if permissions_are_ignored(&sandbox.data) {
        set_mode(&sandbox.data, 0o700);
        return;
    }

    // An index path inside an unreadable directory is a storage failure, not
    // a missing file that reads as an empty index.
    sandbox.cmd().arg("list").assert().code(3);
    sandbox.cmd().args(["goto", "overdosecd"]).assert().code(3);

    set_mode(&sandbox.data, 0o700);
}

#[test]
fn concurrent_adds_do_not_lose_entries() {
    {
        let sandbox = Sandbox::new();

        let mut children = Vec::new();
        for index in 0..5 {
            let path = sandbox.project(&format!("concurrent-{index}"));
            let child = sandbox
                .std_cmd()
                .arg("add")
                .arg(&path)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn add");
            children.push((path, child));
        }
        for (path, mut child) in children {
            // Five racing adds can legally hit the ~500 ms lock timeout
            // (SQLite's busy wait especially, on a loaded machine); the
            // invariant under test is that no add is *lost*, so a timed-out
            // one is retried rather than treated as a data-loss signal.
            let mut added = child.wait().expect("wait for add").success();
            for _ in 0..3 {
                if added {
                    break;
                }
                added = sandbox
                    .std_cmd()
                    .arg("add")
                    .arg(&path)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()
                    .expect("retry add")
                    .success();
            }
            assert!(added, "a concurrent add failed even after retries");
        }

        let output = sandbox.cmd().args(["list", "--json"]).output().unwrap();
        let value: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            value["projects"].as_array().unwrap().len(),
            5,
            "concurrent adds lost entries"
        );
    }
}

#[test]
fn pin_floats_a_project_to_the_top() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("alpha"));
        sandbox.add(&sandbox.project("bravo"));

        sandbox
            .cmd()
            .args(["pin", "bravo"])
            .assert()
            .success()
            .stdout(predicate::str::contains("pinned `bravo`"));

        let output = sandbox.cmd().arg("list").output().unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let alpha = text.find("alpha").expect("alpha row");
        let bravo = text.find("bravo").expect("bravo row");
        assert!(
            bravo < alpha,
            "a pinned project should float first:\n{text}"
        );
        assert!(text.contains("★ bravo"), "missing pin marker:\n{text}");

        sandbox
            .cmd()
            .args(["info", "bravo"])
            .assert()
            .success()
            .stdout(predicate::str::contains("pinned:    yes"));
    }
}

#[test]
fn pin_and_unpin_are_idempotent() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("alpha"));

        sandbox
            .cmd()
            .args(["unpin", "alpha"])
            .assert()
            .success()
            .stdout(predicate::str::contains("already unpinned"));

        sandbox.cmd().args(["pin", "alpha"]).assert().success();

        sandbox
            .cmd()
            .args(["pin", "alpha"])
            .assert()
            .success()
            .stdout(predicate::str::contains("already pinned"));

        sandbox
            .cmd()
            .args(["unpin", "alpha"])
            .assert()
            .success()
            .stdout(predicate::str::contains("unpinned `alpha`"));
    }
}

#[test]
fn rename_changes_the_name_and_goto_follows() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("real-directory");
        sandbox.add(&project);

        sandbox
            .cmd()
            .args(["rename", "real-directory", "over"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "renamed `real-directory` -> `over`",
            ));

        sandbox
            .cmd()
            .args(["goto", "over"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&project)));

        sandbox
            .cmd()
            .args(["info", "over"])
            .assert()
            .success()
            .stdout(predicate::str::contains("name:      over"));
    }
}

#[test]
fn rename_collision_requires_force() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("alpha"));
        sandbox.add(&sandbox.project("beta"));

        sandbox
            .cmd()
            .args(["rename", "alpha", "beta"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains("already named `beta`"));

        sandbox
            .cmd()
            .args(["rename", "alpha", "beta", "--force"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("renamed `alpha` -> `beta`")
                    .and(predicate::str::contains("another project is already named")),
            );
    }
}

#[test]
fn alias_add_and_remove_round_trip() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("overdosecd");
        sandbox.add(&project);

        sandbox
            .cmd()
            .args(["alias", "add", "overdosecd", "w"])
            .assert()
            .success()
            .stdout(predicate::str::contains("added alias `w` to `overdosecd`"));

        sandbox
            .cmd()
            .args(["goto", "w"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&project)));

        sandbox
            .cmd()
            .args(["alias", "add", "overdosecd", "W"])
            .assert()
            .success()
            .stdout(predicate::str::contains("is already set on"));

        sandbox
            .cmd()
            .args(["alias", "remove", "overdosecd", "W"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "removed alias `W` from `overdosecd`",
            ));

        sandbox
            .cmd()
            .args(["alias", "remove", "overdosecd", "w"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains(
                "alias `w` is not set on `overdosecd`",
            ));
    }
}

#[test]
fn tag_add_and_remove_round_trip() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));

        sandbox
            .cmd()
            .args(["tag", "add", "overdosecd", "rust"])
            .assert()
            .success()
            .stdout(predicate::str::contains("added tag `rust` to `overdosecd`"));

        sandbox
            .cmd()
            .args(["info", "overdosecd"])
            .assert()
            .success()
            .stdout(predicate::str::contains("tags:      rust"));

        sandbox
            .cmd()
            .args(["tag", "add", "overdosecd", "Rust"])
            .assert()
            .success()
            .stdout(predicate::str::contains("is already set on"));

        sandbox
            .cmd()
            .args(["tag", "remove", "overdosecd", "RUST"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "removed tag `RUST` from `overdosecd`",
            ));

        sandbox
            .cmd()
            .args(["tag", "remove", "overdosecd", "rust"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains(
                "tag `rust` is not set on `overdosecd`",
            ));
    }
}

#[test]
fn mutations_report_ambiguous_targets() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("app-one"));
        sandbox.add(&sandbox.project("app-two"));

        for args in [
            vec!["pin", "app"],
            vec!["unpin", "app"],
            vec!["rename", "app", "renamed"],
            vec!["alias", "add", "app", "a"],
            vec!["tag", "remove", "app", "t"],
        ] {
            sandbox
                .cmd()
                .args(&args)
                .assert()
                .failure()
                .code(1)
                .stderr(predicate::str::contains(
                    "multiple projects matched query: app",
                ));
        }
    }
}

#[test]
fn mutations_report_unknown_targets() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));

        sandbox
            .cmd()
            .args(["pin", "qqqqzz"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains("no project matched query: qqqqzz"));
    }
}

#[test]
fn alias_rejects_an_empty_value() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    sandbox
        .cmd()
        .args(["alias", "add", "overdosecd", "  "])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("alias must not be empty"));
}

#[test]
fn init_includes_the_mutation_subcommands() {
    let sandbox = Sandbox::new();
    sandbox
        .cmd()
        .args(["init", "zsh"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("pin")
                .and(predicate::str::contains("unpin"))
                .and(predicate::str::contains("rename"))
                .and(predicate::str::contains("alias"))
                .and(predicate::str::contains("tag")),
        );
}

/// Writes a minimal `.git` directory so tests never need a git binary.
fn make_repo(dir: &Path, head: &str, remote: Option<(&str, &str)>) {
    let git = dir.join(".git");
    fs::create_dir_all(&git).expect("create .git");
    fs::write(git.join("HEAD"), head).expect("write HEAD");

    let mut config = String::from("[core]\n\trepositoryformatversion = 0\n");
    if let Some((name, url)) = remote {
        config.push_str(&format!(
            "[remote \"{name}\"]\n\turl = {url}\n\tfetch = +refs/heads/*:refs/remotes/{name}/*\n"
        ));
    }
    fs::write(git.join("config"), config).expect("write config");
}

#[test]
fn info_shows_branch_and_remote_for_repositories() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("overdosecd");
        make_repo(
            &project,
            "ref: refs/heads/main\n",
            Some(("origin", "git@github.com:Dead-Abyss/overdosecd.git")),
        );
        sandbox.add(&project);

        sandbox
            .cmd()
            .args(["info", "overdosecd"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("git:       yes")
                    .and(predicate::str::contains("branch:    main"))
                    .and(predicate::str::contains(
                        "remote:    origin git@github.com:Dead-Abyss/overdosecd.git",
                    )),
            );
    }
}

#[test]
fn included_git_config_is_honored_and_sanitized() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("included");
        make_repo(&project, "ref: refs/heads/main\n", None);
        let git = project.join(".git");
        fs::write(
            git.join("extra.inc"),
            "[url \"git@github.com:\"]\n\tinsteadOf = https://github.com/\n\
             [remote \"origin\"]\n\turl = https://github.com/Dead-Abyss/overdosecd.git\n",
        )
        .unwrap();
        fs::write(
            git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n[include]\n\tpath = extra.inc\n",
        )
        .unwrap();
        sandbox.add(&project);

        sandbox
            .cmd()
            .args(["info", "included"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "remote:    origin git@github.com:Dead-Abyss/overdosecd.git",
            ));

        // A hostile include cannot reach the terminal.
        let hostile = sandbox.project("hostile");
        make_repo(&hostile, "ref: refs/heads/main\n", None);
        let git = hostile.join(".git");
        fs::write(
            git.join("evil.inc"),
            "[remote \"origin\"]\n\turl = https://x.example/\u{1b}]52;c;QQ\n",
        )
        .unwrap();
        fs::write(
            git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n[include]\n\tpath = evil.inc\n",
        )
        .unwrap();
        sandbox.add(&hostile);

        sandbox
            .cmd()
            .args(["info", "hostile"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("remote:    -")
                    .and(predicate::str::contains("\u{1b}").not()),
            );
    }
}

#[test]
fn goto_finds_a_project_by_repository_name() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("local-name");
        make_repo(
            &project,
            "ref: refs/heads/main\n",
            Some(("origin", "git@github.com:acme/widgets.git")),
        );
        sandbox.add(&project);

        let expected = format!("{}\n", sandbox.canonical(&project));
        sandbox
            .cmd()
            .args(["goto", "widgets"])
            .assert()
            .success()
            .stdout(expected.clone());

        sandbox
            .cmd()
            .args(["goto", "acme/widgets"])
            .assert()
            .success()
            .stdout(expected);
    }
}

#[test]
fn detached_head_is_reported() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("overdosecd");
        make_repo(&project, "0123456789abcdef0123456789abcdef01234567\n", None);
        sandbox.add(&project);

        sandbox
            .cmd()
            .args(["info", "overdosecd"])
            .assert()
            .success()
            .stdout(
                predicate::str::contains("branch:    detached (0123456)")
                    .and(predicate::str::contains("remote:    -")),
            );
    }
}

#[test]
fn index_files_without_git_metadata_still_load() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("legacy");
    let canonical = sandbox.canonical(&project);
    // Encode the path as JSON so it is embedded safely.
    let path_json = serde_json::to_string(&canonical).expect("encode path");
    fs::create_dir_all(&sandbox.data).unwrap();
    fs::write(
        sandbox.data.join("projects.json"),
        format!(
            r#"{{"version":1,"projects":[{{"id":"abc12345","name":"legacy","path":{path_json},"aliases":[],"tags":[],"created_at":"2026-09-28T00:00:00Z","last_used_at":null,"use_count":0,"pinned":false}}]}}"#
        ),
    )
    .unwrap();

    sandbox
        .cmd()
        .args(["goto", "legacy"])
        .assert()
        .success()
        .stdout(format!("{canonical}\n"));

    sandbox
        .cmd()
        .args(["info", "legacy"])
        .assert()
        .success()
        .stdout(predicate::str::contains("git:       no"));
}

#[test]
fn add_force_refreshes_git_metadata() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("notes");
        sandbox.add(&project);

        // The directory becomes a repository after it was indexed.
        make_repo(
            &project,
            "ref: refs/heads/main\n",
            Some(("origin", "git@github.com:o/widgets.git")),
        );

        sandbox
            .cmd()
            .arg("add")
            .arg(&project)
            .arg("--force")
            .assert()
            .success();

        sandbox
            .cmd()
            .args(["goto", "widgets"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&project)));
    }
}

#[test]
fn doctor_reports_a_clean_index() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));

        sandbox.cmd().arg("doctor").assert().success().stdout(
            predicate::str::contains("1 project)")
                .and(predicate::str::contains("storage: "))
                .and(predicate::str::contains("no problems found")),
        );
    }
}

#[test]
fn doctor_reports_stale_paths_with_exit_1() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("gone");
        sandbox.add(&project);
        fs::remove_dir_all(&project).expect("remove project dir");

        sandbox.cmd().arg("doctor").assert().code(1).stdout(
            predicate::str::contains("stale: `gone`")
                .and(predicate::str::contains("directory no longer exists")),
        );
    }
}

#[test]
fn doctor_reports_duplicate_names() {
    {
        let sandbox = Sandbox::new();

        let one = sandbox.project("one");
        let two = sandbox.project("two");
        sandbox
            .cmd()
            .arg("add")
            .arg(&one)
            .args(["--name", "App"])
            .assert()
            .success();
        sandbox
            .cmd()
            .arg("add")
            .arg(&two)
            .args(["--name", "app"])
            .assert()
            .success();

        sandbox
            .cmd()
            .arg("doctor")
            .assert()
            .code(1)
            .stdout(predicate::str::contains(
                "duplicate name: `App` is used by 2 projects",
            ));
    }
}

#[test]
fn doctor_reports_control_characters_in_indexed_values() {
    // JSON-only on purpose: the entry must be hand-written, because every
    // entry point refuses control characters.
    let sandbox = Sandbox::new();
    let project = sandbox.project("guarded");
    let canonical = sandbox.canonical(&project);
    let path_json = serde_json::to_string(&canonical).expect("encode path");
    fs::create_dir_all(&sandbox.data).unwrap();
    fs::write(
        sandbox.data.join("projects.json"),
        format!(
            r#"{{"version":1,"projects":[{{"id":"abc12345","name":"bad\u001bname","path":{path_json},"aliases":[],"tags":[],"created_at":"2026-09-28T00:00:00Z","last_used_at":null,"use_count":0,"pinned":false}}]}}"#
        ),
    )
    .unwrap();

    sandbox.cmd().arg("doctor").assert().code(1).stdout(
        predicate::str::contains("unsafe characters")
            .and(predicate::str::contains("unsafe:"))
            .and(predicate::str::contains(r"\u{1b}")),
    );
}

#[test]
fn doctor_reports_quarantine_files_without_deleting_them() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    let quarantined = sandbox.data.join("projects.json.corrupt-20260101000000");
    fs::write(&quarantined, "{ not json").expect("write quarantine file");

    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("quarantine:"));

    assert!(
        quarantined.exists(),
        "doctor must never delete quarantined files"
    );
}

#[test]
fn doctor_fix_refuses_without_a_terminal() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("gone");
    sandbox.add(&project);
    fs::remove_dir_all(&project).expect("remove project dir");

    sandbox
        .cmd()
        .args(["doctor", "--fix"])
        .write_stdin("")
        .assert()
        .code(1)
        .stderr(predicate::str::contains(
            "refusing to repair in a non-interactive shell",
        ));
}

#[test]
fn doctor_refresh_updates_stored_git_remotes() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("checkout");
        make_repo(
            &project,
            "ref: refs/heads/main\n",
            Some(("origin", "git@github.com:o/old-name.git")),
        );
        sandbox.add(&project);

        // The remote changes outside overdosecd's knowledge.
        make_repo(
            &project,
            "ref: refs/heads/main\n",
            Some(("origin", "git@github.com:o/new-name.git")),
        );
        sandbox.cmd().args(["goto", "new-name"]).assert().code(1);

        sandbox
            .cmd()
            .args(["doctor", "--refresh"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "refreshed metadata: 1 of 1 projects updated",
            ));

        sandbox
            .cmd()
            .args(["goto", "new-name"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&project)));

        sandbox
            .cmd()
            .args(["doctor", "--refresh"])
            .assert()
            .success()
            .stdout(predicate::str::contains("metadata is up to date"));
    }
}

#[cfg(unix)]
#[test]
fn doctor_reports_a_loose_data_directory() {
    use std::os::unix::fs::PermissionsExt;

    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));
        fs::set_permissions(&sandbox.data, fs::Permissions::from_mode(0o755)).expect("chmod 0755");

        sandbox
            .cmd()
            .arg("doctor")
            .assert()
            .code(1)
            .stdout(predicate::str::contains("expected 0700"));

        fs::set_permissions(&sandbox.data, fs::Permissions::from_mode(0o700))
            .expect("restore 0700");
        sandbox.cmd().arg("doctor").assert().success();
    }
}

#[cfg(unix)]
#[test]
fn doctor_reports_an_unwritable_data_dir() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    // No index: with one, the writable open SQLite needs would fail first.
    fs::create_dir_all(&sandbox.data).expect("create data dir");

    fs::set_permissions(&sandbox.data, fs::Permissions::from_mode(0o500)).expect("chmod 0500");
    sandbox.cmd().arg("doctor").assert().code(1).stdout(
        predicate::str::contains("data directory").and(predicate::str::contains("is not writable")),
    );

    // Restore write access so the tempdir can be cleaned up.
    fs::set_permissions(&sandbox.data, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
}

#[test]
fn config_file_tightens_the_ambiguity_margin() {
    {
        let sandbox = Sandbox::new();

        let shallow = sandbox.project("app-one");
        let deep = sandbox.project("deep/nested/app-two");
        sandbox.add(&shallow);
        sandbox.add(&deep);

        sandbox
            .cmd()
            .args(["goto", "app"])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains(
                "multiple projects matched query: app",
            ));

        let config = sandbox.write_config("[matching]\nambiguity_margin = 0\n");
        sandbox
            .cmd()
            .env("OVERDOSECD_CONFIG", &config)
            .args(["goto", "app"])
            .assert()
            .success()
            .stdout(format!("{}\n", sandbox.canonical(&shallow)));
    }
}

#[test]
fn broken_config_fails_with_exit_3() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));
        let config = sandbox.write_config("[matching]\ndepth_penalty = -3\n");

        sandbox
            .cmd()
            .env("OVERDOSECD_CONFIG", &config)
            .arg("list")
            .assert()
            .failure()
            .code(3)
            .stderr(
                predicate::str::contains("invalid config")
                    .and(predicate::str::contains("overdosecd-config.toml"))
                    .and(predicate::str::contains("matching.depth_penalty")),
            );
    }
}

#[test]
fn missing_config_override_fails_with_exit_3() {
    {
        let sandbox = Sandbox::new();

        sandbox
            .cmd()
            .env(
                "OVERDOSECD_CONFIG",
                sandbox.root.join("no-such-config.toml"),
            )
            .arg("list")
            .assert()
            .failure()
            .code(3)
            .stderr(predicate::str::contains("config file not found"));
    }
}

#[test]
fn color_flag_overrides_no_color() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    sandbox
        .cmd()
        .args(["--color", "always", "list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{1b}["));

    sandbox
        .cmd()
        .args(["list", "--color", "never"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{1b}[").not());
}

#[test]
fn color_reaches_info_doctor_and_ambiguity_output() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("app-one"));
    sandbox.add(&sandbox.project("app-two"));
    let stale = sandbox.project("vanishing");
    sandbox.add(&stale);

    // `info` dims its labels.
    sandbox
        .cmd()
        .env("OVERDOSECD_THEME", "base")
        .args(["--color", "always", "info", "app-one"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{1b}[90mname:"));

    fs::remove_dir_all(&stale).expect("remove project dir");

    // `doctor` renders issue kinds in red.
    sandbox
        .cmd()
        .env("OVERDOSECD_THEME", "base")
        .args(["--color", "always", "doctor"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("\u{1b}[31mstale:"));

    // Ambiguous candidates bold the names on stderr.
    sandbox
        .cmd()
        .env("OVERDOSECD_THEME", "base")
        .args(["--color", "always", "goto", "app"])
        .assert()
        .code(1)
        .stderr(
            predicate::str::contains("\u{1b}[1mapp-one")
                .and(predicate::str::contains("\u{1b}[90m")),
        );
}

#[test]
fn config_and_environment_can_force_color() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    let config = sandbox.write_config("[general]\ncolor = \"always\"\n");
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{1b}["));

    sandbox
        .cmd()
        .env("OVERDOSECD_COLOR", "always")
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{1b}["));

    sandbox
        .cmd()
        .env("OVERDOSECD_COLOR", "rainbow")
        .arg("list")
        .assert()
        .failure()
        .code(3)
        .stderr(predicate::str::contains("OVERDOSECD_COLOR"));

    sandbox
        .cmd()
        .env("OVERDOSECD_THEME", "neon")
        .arg("list")
        .assert()
        .failure()
        .code(3)
        .stderr(predicate::str::contains("OVERDOSECD_THEME"));
}

#[cfg(target_os = "linux")]
#[test]
fn platform_config_file_is_picked_up() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    let path = sandbox
        .root
        .join("config")
        .join("overdosecd")
        .join("config.toml");
    fs::create_dir_all(path.parent().expect("config parent")).expect("create config dir");
    fs::write(&path, "[general]\ncolor = \"always\"\n").expect("write config");

    sandbox
        .cmd()
        .arg("list")
        .assert()
        .success()
        .stdout(predicate::str::contains("\u{1b}["));
}

#[test]
fn doctor_reports_the_config_file() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));

        let config = sandbox.write_config("[general]\ncolor = \"never\"\n");
        sandbox
            .cmd()
            .env("OVERDOSECD_CONFIG", &config)
            .arg("doctor")
            .assert()
            .success()
            .stdout(
                predicate::str::contains("config:")
                    .and(predicate::str::contains("overdosecd-config.toml"))
                    .and(predicate::str::contains("no problems found")),
            );

        // Drop the sandbox's config file (which selects SQLite) to exercise
        // the "no config, built-in defaults apply" path.
        sandbox
            .cmd()
            .env_remove("OVERDOSECD_CONFIG")
            .arg("doctor")
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "(not found; built-in defaults apply)",
            ));
    }
}

#[test]
fn doctor_reports_config_problems_as_issues() {
    {
        let sandbox = Sandbox::new();

        sandbox.add(&sandbox.project("overdosecd"));
        let config = sandbox.write_config("this is not toml =");

        sandbox
            .cmd()
            .env("OVERDOSECD_CONFIG", &config)
            .arg("doctor")
            .assert()
            .code(1)
            .stdout(
                predicate::str::contains("config:")
                    .and(predicate::str::contains("overdosecd-config.toml"))
                    .and(predicate::str::contains("issues (1)")),
            );
    }
}

#[test]
fn confident_goto_refuses_fuzzy_matches() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    // A prefix match is confident.
    sandbox
        .cmd()
        .args(["goto", "--confident", "over"])
        .assert()
        .success()
        .stdout(predicate::str::contains("overdosecd"));

    // A fuzzy-only match is not: exit 1, nothing on stdout, and a hint on
    // stderr (the wrapper turns this into the picker).
    sandbox
        .cmd()
        .args(["goto", "--confident", "odscd"])
        .assert()
        .code(1)
        .stdout("")
        .stderr(
            predicate::str::contains("no confident match")
                .and(predicate::str::contains("overdosecd"))
                .and(predicate::str::contains("fuzzy name")),
        );

    // Without the flag the same fuzzy query still jumps.
    sandbox
        .cmd()
        .args(["goto", "odscd"])
        .assert()
        .success()
        .stdout(predicate::str::contains("overdosecd"));

    // Every term of a multi-word query obeys the same rule.
    sandbox.add(&sandbox.project("rust-web-app"));
    sandbox
        .cmd()
        .args(["goto", "--confident", "rust", "web"])
        .assert()
        .failure()
        .code(1);
}

#[test]
fn ui_on_an_empty_index_reports_it() {
    let sandbox = Sandbox::new();

    // Home discovery is on by default, so an empty index only reports the
    // old error when the fallback is switched off.
    let config = sandbox.write_config("[discovery]\nhome = false\n");
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .arg("ui")
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("no projects indexed"));
}

#[cfg(unix)]
#[test]
fn ui_on_an_empty_index_opens_with_discovery() {
    let sandbox = Sandbox::new();

    // With discovery on, the picker starts and the empty index is no longer
    // an error; without a terminal it refuses on that instead.
    sandbox
        .ttyless_cmd()
        .timeout(std::time::Duration::from_secs(30))
        .arg("ui")
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("needs a terminal"));
}

// Display invariant: no command's stdout or stderr carries a terminal
// control byte for any stored or live value. The sandbox sets `NO_COLOR=1`,
// so even the colour path stays silent and any 0x1b byte is a defect.

/// Writes a hand-built legacy JSON index (the migration's input; the entry
/// guards refuse hostile values, so a planted file is the only way to
/// exercise the load path).
fn write_json_index(sandbox: &Sandbox, projects: serde_json::Value) {
    fs::create_dir_all(&sandbox.data).expect("create data dir");
    let body = serde_json::json!({ "version": 1, "projects": projects });
    fs::write(
        sandbox.data.join("projects.json"),
        serde_json::to_string_pretty(&body).expect("encode index"),
    )
    .expect("write index");
}

/// A planted project whose name, alias, tag, and stored remote all carry
/// characters no entry point would accept. Returns the hostile name.
fn plant_hostile_values(sandbox: &Sandbox, canonical_path: &str) -> String {
    let name = "hostile\u{1b}]52;c;QQ";
    let alias = "alias\u{202e}bidi";
    let tag = "tag\u{2066}iso";
    let url = "git@github.com:x/\u{1b}[31mevil.git";
    // Enter through `add` (the only path that refuses nothing hostile in a
    // path), then plant the hostile values in the database.
    sandbox.add(Path::new(canonical_path));
    let connection = rusqlite::Connection::open(sandbox.index_file()).expect("open database");
    connection
        .execute(
            "UPDATE projects SET name = ?1, aliases = ?2, tags = ?3, \
             git = 1, git_remote_name = 'origin', git_remote_url = ?4",
            rusqlite::params![
                name,
                serde_json::json!([alias]).to_string(),
                serde_json::json!([tag]).to_string(),
                url
            ],
        )
        .expect("plant hostile values");
    name.to_owned()
}

/// Fails when either stream carries a terminal escape or bell byte.
fn assert_no_control_bytes(output: &std::process::Output, what: &str) {
    for (stream, bytes) in [("stdout", &output.stdout), ("stderr", &output.stderr)] {
        assert!(
            !bytes.contains(&0x1b) && !bytes.contains(&0x07),
            "{what}: {stream} carried a terminal control byte:\n{}",
            String::from_utf8_lossy(bytes)
        );
    }
}

#[test]
fn planted_index_values_never_reach_the_terminal_raw() {
    {
        let sandbox = Sandbox::new();

        let project = sandbox.project("hostile");
        let canonical = sandbox.canonical(&project);
        let _name = plant_hostile_values(&sandbox, &canonical);

        // The row is escaped, not hidden: `list` still shows the project.
        let listed = sandbox.cmd().arg("list").output().expect("list");
        let text = String::from_utf8_lossy(&listed.stdout);
        assert!(
            text.contains("hostile\\u{1b}]52;c;QQ"),
            "escaped name: {text}"
        );
        assert!(text.contains("\\u{202e}"), "escaped alias: {text}");
        assert!(text.contains("\\u{2066}"), "escaped tag: {text}");

        // `complete` refuses the unsafe candidate outright (it runs on every
        // TAB press and the shell pastes its output into the command line).
        let completed = sandbox
            .cmd()
            .args(["complete", "hostile"])
            .output()
            .expect("complete");
        assert!(
            completed.stdout.is_empty(),
            "unsafe completion candidate: {:?}",
            completed.stdout
        );

        for args in [
            vec!["list"],
            vec!["list", "--debug"],
            vec!["info", "hostile"],
            vec!["doctor"],
            vec!["complete", "hostile"],
            vec!["goto", "--debug", "hostile"],
            vec!["alias", "add", "hostile", "fresh"],
            vec!["remove", "hostile", "--yes"],
        ] {
            let output = sandbox.cmd().args(&args).output().expect("run");
            assert_no_control_bytes(&output, &format!("{args:?}"));
        }
    }
}

/// The renderer invariant as a property: for *arbitrary* stored values, no
/// command may put an `ESC` or `BEL` on either stream (the sandbox pins
/// `NO_COLOR=1`, so any such byte would be a real leak). The planted-values
/// test above pins the known-bad shapes; this one fuzzes the renderers.
#[test]
fn arbitrary_stored_values_never_emit_a_terminal_escape() {
    use proptest::prelude::*;
    use proptest::test_runner::Config as ProptestConfig;

    // NUL is the one character argv cannot carry, and these values are also
    // passed as query arguments below.
    let clean = |chars: Vec<char>| -> String { chars.into_iter().filter(|c| *c != '\0').collect() };

    proptest!(ProptestConfig::with_cases(16), |(
        name in proptest::collection::vec(proptest::char::any(), 0..16),
        alias in proptest::collection::vec(proptest::char::any(), 0..16),
        tag in proptest::collection::vec(proptest::char::any(), 0..16),
        remote_name in proptest::collection::vec(proptest::char::any(), 0..8),
        remote_url in proptest::collection::vec(proptest::char::any(), 0..24),
    )| {
        let name = clean(name);
        let alias = clean(alias);
        let tag = clean(tag);
        let remote_name = clean(remote_name);
        let remote_url = clean(remote_url);

        let sandbox = Sandbox::new();
        let project = sandbox.project("probe");
        let canonical = sandbox.canonical(&project);
        write_json_index(
            &sandbox,
            serde_json::json!([{
                "id": "abc12345",
                "name": name,
                "path": canonical,
                "aliases": [alias],
                "tags": [tag],
                "created_at": "2026-09-28T00:00:00Z",
                "last_used_at": null,
                "use_count": 0,
                "pinned": false,
                "git": { "remote_name": remote_name, "remote_url": remote_url },
            }]),
        );

        for args in [
            vec!["list"],
            vec!["list", "--debug"],
            vec!["info", name.as_str()],
            vec!["doctor"],
            vec!["complete", ""],
            vec!["goto", "--debug", name.as_str()],
        ] {
            let output = sandbox.cmd().args(&args).output().expect("run");
            assert_no_control_bytes(&output, &format!("{args:?}"));
        }
    });
}

/// JSON-only on purpose: the entry must be hand-written, and Unix is the
/// platform where a directory name can carry an escape byte.
#[cfg(unix)]
#[test]
fn goto_refuses_a_path_a_terminal_would_mangle() {
    let sandbox = Sandbox::new();
    let dir = sandbox.projects.join("victim\u{1b}]52;c;QQ");
    fs::create_dir_all(&dir).expect("create hostile dir");
    write_json_index(
        &sandbox,
        serde_json::json!([{
            "id": "abc12345",
            "name": "victim",
            "path": sandbox.canonical(&dir),
            "aliases": [],
            "tags": [],
            "created_at": "2026-09-28T00:00:00Z",
            "last_used_at": null,
            "use_count": 0,
            "pinned": false,
            "git": null,
        }]),
    );

    let output = sandbox
        .cmd()
        .args(["goto", "victim"])
        .output()
        .expect("run");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output.stdout.is_empty(),
        "stdout must stay empty for the wrapper: {:?}",
        output.stdout
    );
    assert_no_control_bytes(&output, "goto");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing to print a path"),
        "stderr: {stderr}"
    );
}

/// JSON-only: the hostile name is Unix-only (Win32 forbids control bytes in
/// file names), and the config file is what turns the hint on.
#[cfg(unix)]
#[test]
fn hook_hint_escapes_a_hostile_directory_name() {
    let sandbox = Sandbox::new();
    let config = sandbox.write_config("[general]\nhint = true\n");
    let dir = sandbox.projects.join("watched\u{1b}]0;pwned");
    fs::create_dir_all(&dir).expect("create hostile dir");

    let mut last = None;
    for _ in 0..3 {
        last = Some(
            sandbox
                .cmd()
                .env("OVERDOSECD_CONFIG", &config)
                .arg("hook")
                .current_dir(&dir)
                .output()
                .expect("run hook"),
        );
    }
    let output = last.expect("hook ran three times");
    assert!(output.status.success(), "the hook never fails a cd");
    assert_no_control_bytes(&output, "hook hint");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("visits"), "the third visit hints: {stderr}");
    assert!(
        stderr.contains("\\u{1b}"),
        "the hostile name renders escaped: {stderr}"
    );
}

/// JSON-only on purpose: `add` refuses to store a dirty remote, so only a
/// planted index can exercise the stored-metadata check.
#[test]
fn doctor_reports_unsafe_git_metadata_from_a_planted_index() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("planted");
    write_json_index(
        &sandbox,
        serde_json::json!([{
            "id": "abc12345",
            "name": "planted",
            "path": sandbox.canonical(&project),
            "aliases": [],
            "tags": [],
            "created_at": "2026-09-28T00:00:00Z",
            "last_used_at": null,
            "use_count": 0,
            "pinned": false,
            "git": { "remote_name": "origin", "remote_url": "git@host/\u{1b}[31mx" },
        }]),
    );

    let output = sandbox.cmd().arg("doctor").output().expect("run doctor");
    assert_eq!(output.status.code(), Some(1));
    assert_no_control_bytes(&output, "doctor");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("unsafe:"), "doctor reports it: {text}");
    assert!(
        text.contains("git remote URL"),
        "the field is named: {text}"
    );
}

// Data-directory trust: relative paths, symlinked store files, and
// non-UTF-8 paths are refused before they can choose an index.
// (The same-directory-vs-symlink cases are Unix-only where noted.)

#[test]
fn relative_data_dir_and_config_are_refused() {
    let sandbox = Sandbox::new();

    sandbox
        .cmd()
        .env("OVERDOSECD_DATA_DIR", ".")
        .arg("list")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("must be an absolute path"));

    sandbox
        .cmd()
        .args(["--data-dir", "relative/dir", "list"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("must be an absolute path"));

    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", "config.toml")
        .arg("list")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("must be an absolute path"));
}

/// A planted symlink where the database belongs is refused (never written
/// through) and reported by `doctor`.
#[cfg(unix)]
#[test]
fn a_symlinked_index_is_refused_and_reported() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    let real = sandbox.data.join("real-index.db");
    fs::rename(sandbox.index_file(), &real).expect("move index aside");
    std::os::unix::fs::symlink(&real, sandbox.index_file()).expect("plant symlink");

    sandbox
        .cmd()
        .arg("list")
        .assert()
        .failure()
        .code(3)
        .stderr(predicate::str::contains("symbolic link"));

    // `doctor` is the diagnostic: it reports the link and keeps going.
    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("symlink:").and(predicate::str::contains("projects.db")));
}

/// The legacy file is the one quarantine exists for; each corruption keeps
/// its own copy.
#[test]
fn two_corruptions_keep_both_forensic_copies() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).expect("create data dir");

    for body in ["GARBAGE-FIRST", "GARBAGE-SECOND"] {
        fs::write(sandbox.data.join("projects.json"), body).expect("write garbage index");
        sandbox.cmd().arg("list").assert().code(3);
    }

    let mut quarantined: Vec<String> = fs::read_dir(&sandbox.data)
        .expect("read data dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("projects.json.corrupt-"))
        .collect();
    quarantined.sort();
    assert_eq!(quarantined.len(), 2, "both copies survive: {quarantined:?}");

    let bodies: Vec<String> = quarantined
        .iter()
        .map(|name| fs::read_to_string(sandbox.data.join(name)).expect("read backup"))
        .collect();
    assert!(bodies.iter().any(|body| body == "GARBAGE-FIRST"));
    assert!(bodies.iter().any(|body| body == "GARBAGE-SECOND"));
}

/// Unix-only: paths are arbitrary byte strings.
#[cfg(unix)]
#[test]
fn non_utf8_paths_are_refused_on_both_backends() {
    use std::os::unix::ffi::OsStringExt;

    {
        let sandbox = Sandbox::new();

        let name = std::ffi::OsString::from_vec(b"latin\xffbyte".to_vec());
        let dir = sandbox.projects.join(&name);
        fs::create_dir_all(&dir).expect("create a non-UTF-8 directory");

        let output = sandbox.cmd().arg("add").arg(&dir).output().expect("run");
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("not valid UTF-8"),
            "refused with a clear message: {stderr}"
        );

        // Neither backend stored a row it could never load.
        sandbox
            .cmd()
            .arg("list")
            .assert()
            .success()
            .stdout(predicate::str::contains("no projects yet"));
    }
}

// Parser and walk bounds: third-party stores and repository metadata
// are read through bounded, regular-file-only handles, and the walk honours
// its cap and its multi-component skip rules.

/// Unix-only: FIFOs are a Unix concept.
#[cfg(unix)]
#[test]
fn import_refuses_a_fifo_store_instead_of_hanging() {
    use std::os::unix::ffi::OsStrExt;

    let sandbox = Sandbox::new();
    let dir = sandbox.root.join("autojump");
    fs::create_dir_all(&dir).expect("create store dir");
    let fifo = dir.join("autojump.txt");
    let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).expect("path has no NUL");
    // SAFETY: `mkfifo` creates a named pipe at the given path.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);

    sandbox
        .cmd()
        .env("AUTOJUMP_DATA_DIR", &dir)
        .args(["import", "autojump"])
        .timeout(std::time::Duration::from_secs(10))
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("not a regular file"));
}

/// Unix-only: the fixture is a symlink to a device.
#[cfg(unix)]
#[test]
fn import_refuses_a_device_store() {
    let sandbox = Sandbox::new();
    let dir = sandbox.root.join("autojump");
    fs::create_dir_all(&dir).expect("create store dir");
    std::os::unix::fs::symlink("/dev/zero", dir.join("autojump.txt")).expect("plant link");

    sandbox
        .cmd()
        .env("AUTOJUMP_DATA_DIR", &dir)
        .args(["import", "autojump"])
        .timeout(std::time::Duration::from_secs(10))
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("not a regular file"));
}

#[test]
fn import_ignores_relative_store_entries() {
    let sandbox = Sandbox::new();
    let dir = sandbox.root.join("autojump");
    fs::create_dir_all(&dir).expect("create store dir");
    // The entry names a directory that exists relative to the working
    // directory; resolving it against the cwd would index whatever happens
    // to be there, so a relative entry is malformed input.
    sandbox.project("relative-project");
    fs::write(dir.join("autojump.txt"), "9\trelative-project\n").expect("write store");

    let output = sandbox
        .cmd()
        .current_dir(&sandbox.projects)
        .env("AUTOJUMP_DATA_DIR", &dir)
        .args(["import", "autojump", "--dry-run"])
        .output()
        .expect("run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("nothing to import"), "{stdout}");
    assert!(stdout.contains("1 malformed"), "{stdout}");
}

#[test]
fn scan_skips_the_trash_by_builtin_rule() {
    let sandbox = Sandbox::new();
    fs::create_dir_all(
        sandbox
            .root
            .join(".local/share/Trash/expired/secret-project"),
    )
    .expect("create trash tree");
    fs::create_dir_all(sandbox.root.join("code/visible-project")).expect("create project");

    let output = sandbox
        .cmd()
        .arg("scan")
        .arg(&sandbox.root)
        .output()
        .expect("run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("visible-project"), "{stdout}");
    assert!(
        !stdout.contains("secret-project") && !stdout.contains("Trash"),
        "trash must be skipped: {stdout}"
    );
}

#[test]
fn scan_honours_multi_component_skip_patterns() {
    let sandbox = Sandbox::new();
    let config = sandbox.write_config("[discovery]\nskip = [\"cache/private\"]\n");
    fs::create_dir_all(sandbox.root.join("cache/private/thing")).expect("create private");
    fs::create_dir_all(sandbox.root.join("cache/visible")).expect("create visible");

    let output = sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .arg("scan")
        .arg(&sandbox.root)
        .output()
        .expect("run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("visible"), "{stdout}");
    assert!(!stdout.contains("private"), "skipped by pattern: {stdout}");
}

/// Unix-only: the fixture uses `set_len` to build a large sparse file.
#[cfg(unix)]
#[test]
fn add_survives_an_oversized_git_config() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("hostile-repo");
    fs::create_dir_all(project.join(".git")).expect("create .git");
    let config = fs::File::create(project.join(".git/config")).expect("create config");
    config.set_len(64 << 20).expect("sparse size");
    fs::write(project.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");

    sandbox.cmd().arg("add").arg(&project).assert().success();

    // The repository is still recognized; only the oversized remote is
    // treated as absent.
    sandbox
        .cmd()
        .args(["info", "hostile-repo"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("branch:    main")
                .and(predicate::str::contains("remote:    -")),
        );
}

#[test]
fn notes_round_trip_through_the_cli() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    sandbox
        .cmd()
        .args(["note", "add", "overdosecd", "first line"])
        .assert()
        .success()
        .stdout(predicate::str::contains("added note 1"));
    sandbox
        .cmd()
        .args(["note", "add", "overdosecd", "second"])
        .assert()
        .success()
        .stdout(predicate::str::contains("added note 2"));

    sandbox
        .cmd()
        .args(["note", "list", "overdosecd"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("1. first line").and(predicate::str::contains("2. second")),
        );
    sandbox
        .cmd()
        .args(["info", "overdosecd"])
        .assert()
        .success()
        .stdout(predicate::str::contains("notes:").and(predicate::str::contains("1. first line")));

    sandbox
        .cmd()
        .args(["note", "remove", "overdosecd", "1"])
        .assert()
        .success()
        .stdout(predicate::str::contains("removed note 1"));
    sandbox
        .cmd()
        .args(["note", "list", "overdosecd"])
        .assert()
        .success()
        .stdout(predicate::str::contains("1. second"));
}

#[test]
fn note_guards_refuse_multiline_empty_and_missing() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    // A newline cannot reach the line-oriented output.
    sandbox
        .cmd()
        .args(["note", "add", "overdosecd", "bad\nline"])
        .assert()
        .failure()
        .code(1);
    sandbox
        .cmd()
        .args(["note", "add", "overdosecd", "   "])
        .assert()
        .failure()
        .code(1);
    sandbox
        .cmd()
        .args(["note", "remove", "overdosecd", "9"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("does not exist"));
    sandbox
        .cmd()
        .args(["note", "list", "overdosecd"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no notes"));
}

#[test]
fn doctor_reports_planted_notes_with_control_characters() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("guarded");
    sandbox.add(&project);

    // The entry guards refuse control characters, so the row is planted.
    let connection = rusqlite::Connection::open(sandbox.index_file()).expect("open database");
    let id: String = connection
        .query_row("SELECT id FROM projects LIMIT 1", [], |row| row.get(0))
        .expect("read id");
    connection
        .execute(
            "INSERT INTO notes (project_id, seq, text) VALUES (?1, 0, ?2)",
            rusqlite::params![id, "bad\u{1b}note"],
        )
        .expect("plant note");
    drop(connection);

    sandbox.cmd().arg("doctor").assert().code(1).stdout(
        predicate::str::contains("unsafe:")
            .and(predicate::str::contains("note"))
            .and(predicate::str::contains(r"\u{1b}")),
    );
}

#[test]
fn profile_round_trips_and_enter_applies_it() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("overdosecd");
    sandbox.add(&project);
    let path = sandbox.canonical(&project);

    // Without [general] hooks, `enter` stays silent.
    sandbox
        .cmd()
        .args(["enter", "bash", &path])
        .assert()
        .success()
        .stdout("");

    sandbox
        .cmd()
        .args(["profile", "env", "add", "overdosecd", "EDITOR=vim"])
        .assert()
        .success()
        .stdout(predicate::str::contains("set EDITOR"));
    sandbox
        .cmd()
        .args(["profile", "env", "add", "overdosecd", "GREETING=it's fine"])
        .assert()
        .success();
    sandbox
        .cmd()
        .args(["profile", "run", "set", "overdosecd", "echo entered"])
        .assert()
        .success()
        .stdout(predicate::str::contains("run-on-enter"));

    sandbox
        .cmd()
        .args(["profile", "show", "overdosecd"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("env EDITOR=vim")
                .and(predicate::str::contains("env GREETING=it's fine"))
                .and(predicate::str::contains("run echo entered")),
        );

    let config = sandbox.write_config("[general]\nhooks = true\n");
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .args(["enter", "bash", &path])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("export EDITOR='vim'")
                .and(predicate::str::contains("export GREETING='it'\\''s fine'"))
                .and(predicate::str::contains(
                    "eval -- 'echo entered' || printf 'overdosecd: enter command failed",
                )),
        )
        .stderr(predicate::str::contains("running: echo entered"));

    // Fish gets its own spelling of the same profile.
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .args(["enter", "fish", &path])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("set -gx EDITOR 'vim'").and(predicate::str::contains(
                "printf '%s\\n' 'echo entered' | source\nor echo",
            )),
        );

    // A jumped-to directory without a profile stays silent.
    let other = sandbox.project("other");
    sandbox.add(&other);
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .args(["enter", "bash", &sandbox.canonical(&other)])
        .assert()
        .success()
        .stdout("");

    // Clearing works and is idempotent afterwards.
    sandbox
        .cmd()
        .args(["profile", "run", "clear", "overdosecd"])
        .assert()
        .success()
        .stdout(predicate::str::contains("cleared"));
    sandbox
        .cmd()
        .args(["profile", "run", "clear", "overdosecd"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no run-on-enter"));
}

#[test]
fn profile_guards_refuse_bad_keys_and_values() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    sandbox
        .cmd()
        .args(["profile", "env", "add", "overdosecd", "1BAD=x"])
        .assert()
        .failure()
        .code(1);
    sandbox
        .cmd()
        .args(["profile", "env", "add", "overdosecd", "NOEQUALS"])
        .assert()
        .failure()
        .code(1);
    sandbox
        .cmd()
        .args(["profile", "env", "add", "overdosecd", "OK=bad\nvalue"])
        .assert()
        .failure()
        .code(1);
    sandbox
        .cmd()
        .args(["profile", "run", "set", "overdosecd", "bad\ncmd"])
        .assert()
        .failure()
        .code(1);
    sandbox
        .cmd()
        .args(["profile", "env", "remove", "overdosecd", "MISSING"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("not set"));
    sandbox
        .cmd()
        .args(["profile", "show", "overdosecd"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no profile"));
}

#[test]
fn worktree_queries_and_info_list_siblings() {
    let sandbox = Sandbox::new();
    let main = sandbox.project("repo");
    fs::create_dir_all(main.join(".git")).expect("create .git");
    fs::write(main.join(".git/HEAD"), "ref: refs/heads/main\n").expect("write HEAD");
    fs::write(main.join(".git/config"), "").expect("write config");

    let sibling = sandbox.root.join("repo-feat");
    fs::create_dir_all(&sibling).expect("create sibling");
    let admin = main.join(".git/worktrees/feat");
    fs::create_dir_all(&admin).expect("create admin dir");
    fs::write(
        admin.join("gitdir"),
        format!("{}\n", sibling.join(".git").display()),
    )
    .expect("write gitdir");
    fs::write(admin.join("HEAD"), "ref: refs/heads/feat\n").expect("write sibling HEAD");
    fs::write(
        sibling.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    )
    .expect("write sibling .git");

    sandbox.add(&main);

    // The colon form resolves the project, then the sibling's branch exactly.
    sandbox
        .cmd()
        .args(["goto", "repo:feat"])
        .assert()
        .success()
        .stdout(format!("{}\n", sandbox.canonical(&sibling)));
    sandbox
        .cmd()
        .args(["goto", "repo:main"])
        .assert()
        .success()
        .stdout(format!("{}\n", sandbox.canonical(&main)));
    sandbox
        .cmd()
        .args(["goto", "repo:nope"])
        .assert()
        .failure()
        .code(1);

    sandbox
        .cmd()
        .args(["info", "repo"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("worktrees:")
                .and(predicate::str::contains(sandbox.canonical(&sibling))),
        );
}

#[test]
fn enter_refuses_planted_unsafe_profiles_without_failing() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("overdosecd");
    sandbox.add(&project);
    let config = sandbox.write_config("[general]\nhooks = true\n");

    // A planted index smuggles a hostile variable name and command in.
    let connection = rusqlite::Connection::open(sandbox.index_file()).expect("open database");
    connection
        .execute(
            "UPDATE projects SET env = ?1, enter_cmd = ?2",
            rusqlite::params!["{\"BAD NAME\":\"x\"}", "echo\nrm"],
        )
        .expect("plant profile");
    drop(connection);

    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .args(["enter", "bash", &sandbox.canonical(&project)])
        .assert()
        .success()
        .stdout("")
        .stderr(predicate::str::contains("refusing the profile"));
}

#[test]
fn shell_commands_survive_a_bad_color_environment() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));

    // These run on every keystroke, every cd, and at shell startup; a typo in
    // the environment must not break them.
    for command in ["hook", "complete"] {
        sandbox
            .cmd()
            .env("OVERDOSECD_THEME", "bogus")
            .arg(command)
            .assert()
            .success();
    }
    sandbox
        .cmd()
        .env("OVERDOSECD_COLOR", "bogus")
        .args(["init", "bash"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ocd()"));
    sandbox
        .cmd()
        .env("OVERDOSECD_THEME", "bogus")
        .args(["enter", "bash", "/tmp"])
        .assert()
        .success();

    // Strict commands still refuse the same value.
    sandbox
        .cmd()
        .env("OVERDOSECD_THEME", "bogus")
        .arg("list")
        .assert()
        .failure()
        .code(3);
}

#[test]
fn the_cd_wrapper_keeps_the_status_of_a_successful_cd() {
    let sandbox = Sandbox::new();
    let config = sandbox.write_config("[general]\nhook = true\n");
    let binary = Path::new(env!("CARGO_BIN_EXE_overdosecd"));
    let path = format!(
        "{}:{}",
        binary.parent().expect("binary parent").display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // A relative data dir makes the hook exit non-zero; the cd that already
    // succeeded must still report success.
    let output = sandbox
        .shell_cmd("bash", &path)
        .env("OVERDOSECD_CONFIG", &config)
        .arg("-c")
        .arg(
            r#"eval "$(overdosecd init bash)"; export OVERDOSECD_DATA_DIR=relative; cd /tmp; printf 'status=%s\n' "$?""#,
        )
        .output()
        .expect("run bash");
    assert!(output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("status=0"),
        "stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[test]
fn the_wrapper_jumps_to_a_dash_named_project() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("-x");
    sandbox.add(&project);
    let binary = Path::new(env!("CARGO_BIN_EXE_overdosecd"));
    let path = format!(
        "{}:{}",
        binary.parent().expect("binary parent").display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let output = sandbox
        .shell_cmd("bash", &path)
        .arg("-c")
        .arg(r#"eval "$(overdosecd init bash)"; ocd -x; pwd"#)
        .output()
        .expect("run bash");
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        sandbox.canonical(&project)
    );
}

#[test]
fn profile_show_escapes_planted_env_keys() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    let connection = rusqlite::Connection::open(sandbox.index_file()).expect("open database");
    let planted = serde_json::json!({"PL\u{1b}[31mEY": "value"}).to_string();
    connection
        .execute("UPDATE projects SET env = ?1", rusqlite::params![planted])
        .expect("plant profile");
    drop(connection);

    sandbox
        .cmd()
        .args(["profile", "show", "overdosecd"])
        .assert()
        .success()
        .stdout(predicate::str::contains("PL").and(predicate::str::contains("\u{1b}").not()));
}

#[test]
fn doctor_reports_planted_profile_control_characters() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    let connection = rusqlite::Connection::open(sandbox.index_file()).expect("open database");
    let planted = serde_json::json!({"PL\u{1b}[31mEY": "value"}).to_string();
    connection
        .execute("UPDATE projects SET env = ?1", rusqlite::params![planted])
        .expect("plant profile");
    connection
        .execute(
            "UPDATE projects SET enter_cmd = 'echo\nrm'",
            rusqlite::params![],
        )
        .expect("plant command");
    drop(connection);

    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("env key"));
}

#[test]
fn planted_relative_path_is_refused_by_goto_and_reported_by_doctor() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    let connection = rusqlite::Connection::open(sandbox.index_file()).expect("open database");
    connection
        .execute(
            "UPDATE projects SET path = '..' WHERE name = 'overdosecd'",
            [],
        )
        .expect("plant relative path");
    drop(connection);

    sandbox
        .cmd()
        .args(["goto", "overdosecd"])
        .assert()
        .failure()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("must be an absolute path"));

    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("relative path:"));

    let connection = rusqlite::Connection::open(sandbox.index_file()).expect("open database");
    connection
        .execute(
            "UPDATE projects SET path = '-' WHERE name = 'overdosecd'",
            [],
        )
        .expect("plant dash path");
    drop(connection);

    sandbox
        .cmd()
        .args(["goto", "overdosecd"])
        .assert()
        .failure()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("must be an absolute path"));
}

#[cfg(unix)]
#[test]
fn symlinked_wal_sidecar_is_refused_and_reported_once() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    let real = sandbox.data.join("real-wal");
    fs::write(&real, b"").expect("create target");
    let wal = sandbox.data.join("projects.db-wal");
    let _ = fs::remove_file(&wal);
    std::os::unix::fs::symlink(&real, &wal).expect("plant wal symlink");

    sandbox
        .cmd()
        .arg("list")
        .assert()
        .failure()
        .code(3)
        .stderr(predicate::str::contains("symbolic link"));

    let out = sandbox.cmd().arg("doctor").output().expect("doctor");
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let matches = stdout.matches("projects.db-wal").count();
    assert_eq!(matches, 1, "sidecar symlink reported once: {stdout}");
}

#[cfg(unix)]
#[test]
fn fifo_and_oversized_config_fail_cleanly_without_hanging() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.root).unwrap();
    let fifo = sandbox.root.join("config.fifo");
    let raw = CString::new(fifo.as_os_str().as_bytes()).unwrap();
    // SAFETY: fresh temp path.
    assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);

    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &fifo)
        .arg("list")
        .assert()
        .failure()
        .code(3);

    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &fifo)
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("config:"));

    let huge = sandbox.root.join("huge.toml");
    let f = fs::File::create(&huge).unwrap();
    f.set_len((1 << 20) + 1).unwrap();
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &huge)
        .arg("list")
        .assert()
        .failure()
        .code(3);
}

#[test]
fn relative_import_env_overrides_are_refused() {
    let sandbox = Sandbox::new();
    for (source, var) in [
        ("zoxide", "_ZO_DATA_DIR"),
        ("autojump", "AUTOJUMP_DATA_DIR"),
        ("zsh-z", "ZSHZ_DATA"),
    ] {
        sandbox
            .cmd()
            .env(var, "relative/dir")
            .args(["import", source])
            .assert()
            .failure()
            .code(1)
            .stderr(predicate::str::contains("must be an absolute path"));
    }
}

#[test]
fn wrapper_enter_guards_comments_semicolons_and_background_in_bash_and_zsh() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("alpha");
    sandbox.add(&project);
    let config = sandbox.write_config("[general]\nhooks = true\n");
    let binary = Path::new(env!("CARGO_BIN_EXE_overdosecd"));
    let path = format!(
        "{}:{}",
        binary.parent().expect("binary parent").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    sandbox
        .cmd()
        .args(["profile", "env", "add", "alpha", "ENTERED=yes"])
        .assert()
        .success();

    for cmd in [
        "false # trailing comment",
        "echo ok;",
        "true &",
        "echo 'unterminated",
    ] {
        let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
        conn.execute("UPDATE projects SET enter_cmd = ?1", [cmd])
            .expect("set enter_cmd");
        drop(conn);

        for shell in ["bash", "zsh"] {
            if !has_shell(shell) {
                continue;
            }
            let output = sandbox
                .shell_cmd(shell, &path)
                .env("OVERDOSECD_CONFIG", &config)
                .arg("-c")
                .arg(format!(
                    "eval \"$(overdosecd init {shell})\"; ocd alpha; printf 'STATUS=%s ENTERED=%s\\n' \"$?\" \"$ENTERED\""
                ))
                .output()
                .expect("run shell");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("STATUS=0 ENTERED=yes"),
                "{shell} cmd={cmd:?}: stdout={stdout:?} stderr={stderr:?}"
            );
            if cmd == "echo ok;" {
                // The command really ran in the current shell (proves
                // `eval --` parses in both bash and zsh).
                assert!(stdout.contains("ok"), "{shell}: stdout={stdout:?}");
                assert!(
                    !stderr.contains("enter command failed"),
                    "{shell}: stderr={stderr:?}"
                );
            }
            if cmd.starts_with("false") || cmd.starts_with("echo 'unterminated") {
                assert!(
                    stderr.contains("enter command failed"),
                    "{shell} must warn on a failing command: stderr={stderr:?}"
                );
            }
        }
    }
}

#[test]
fn wrapper_leading_no_track_and_ifs_safety_in_bash_and_zsh() {
    let sandbox = Sandbox::new();
    let project = sandbox.project("my app");
    sandbox.add(&project);
    let binary = Path::new(env!("CARGO_BIN_EXE_overdosecd"));
    let path = format!(
        "{}:{}",
        binary.parent().expect("binary parent").display(),
        std::env::var("PATH").unwrap_or_default()
    );

    for shell in ["bash", "zsh"] {
        if !has_shell(shell) {
            continue;
        }
        let output = sandbox
            .shell_cmd(shell, &path)
            .arg("-c")
            .arg(format!(
                "eval \"$(overdosecd init {shell})\"; IFS=:; ocd --no-track my app; pwd"
            ))
            .output()
            .expect("run shell");
        assert!(
            output.status.success(),
            "{shell}: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            sandbox.canonical(&project),
            "{shell} jump target"
        );
    }

    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    let uses: i64 = conn
        .query_row("SELECT use_count FROM projects", [], |row| row.get(0))
        .expect("use_count");
    assert_eq!(uses, 0, "--no-track must not increment use_count");
}

#[test]
fn list_since_trims_control_whitespace_and_list_json_escapes_dangerous_chars() {
    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("alpha"));

    sandbox
        .cmd()
        .args(["list", "--since", "\t7d\n"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no projects jumped to since 7d"));

    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    conn.execute(
        "UPDATE projects SET name = ?1 WHERE name = 'alpha'",
        ["a\u{202e}b\u{9b}c\u{7f}d"],
    )
    .expect("plant bidi/c1/del");
    drop(conn);

    let out = sandbox
        .cmd()
        .args(["list", "--json"])
        .output()
        .expect("list --json");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf-8");
    assert!(
        !stdout
            .chars()
            .any(|ch| matches!(ch, '\u{202e}' | '\u{9b}' | '\u{7f}')),
        "no raw dangerous chars in JSON output: {stdout:?}"
    );
    let parsed: serde_json::Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(
        parsed["projects"][0]["name"].as_str(),
        Some("a\u{202e}b\u{9b}c\u{7f}d")
    );
}

#[test]
fn completions_is_lenient_with_bogus_env_vars() {
    let sandbox = Sandbox::new();
    sandbox
        .cmd()
        .env("OVERDOSECD_COLOR", "bogus")
        .env("OVERDOSECD_THEME", "bogus")
        .args(["completions", "bash"])
        .assert()
        .success()
        .stdout(predicate::str::contains("_overdosecd"));
}

#[test]
fn scan_rejects_max_depth_zero_and_depth_one_lists_direct_children() {
    let sandbox = Sandbox::new();
    let root = sandbox.root.join("scan-root");
    let child = root.join("child");
    let grand = child.join("grand");
    fs::create_dir_all(&grand).unwrap();
    fs::write(child.join("Cargo.toml"), "[package]").unwrap();

    sandbox
        .cmd()
        .args(["scan", "--home", "--max-depth", "0"])
        .assert()
        .code(2);

    sandbox
        .cmd()
        .arg("scan")
        .arg(&root)
        .args(["--max-depth", "1"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("child (project)")
                .and(predicate::str::contains("grand").not()),
        );
}

#[cfg(unix)]
#[test]
fn doctor_flags_invalid_env_key_visits_perms_and_0575_data_dir() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    sandbox.add(&sandbox.project("overdosecd"));
    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    let planted = serde_json::json!({"BAD NAME": "value"}).to_string();
    conn.execute("UPDATE projects SET env = ?1", [planted])
        .unwrap();
    drop(conn);

    let visits = sandbox.data.join("hook-visits.json");
    let visits_lock = sandbox.data.join("hook-visits.lock");
    fs::write(&visits, "{}").unwrap();
    fs::write(&visits_lock, "").unwrap();
    fs::set_permissions(&visits, fs::Permissions::from_mode(0o644)).unwrap();
    fs::set_permissions(&visits_lock, fs::Permissions::from_mode(0o644)).unwrap();

    sandbox.cmd().arg("doctor").assert().code(1).stdout(
        predicate::str::contains("invalid profile env key")
            .and(predicate::str::contains("hook-visits.json is mode 0644"))
            .and(predicate::str::contains("hook-visits.lock is mode 0644")),
    );

    // An owner-non-writable data directory mode is flagged (and restored by
    // the guard even if the assertion panics). A fresh sandbox has no
    // database yet, so doctor's read-only load needs no write access to the
    // directory and can report the mode.
    let empty = Sandbox::new();
    fs::create_dir_all(&empty.data).expect("create empty data dir");
    let _guard = ModeGuard::set(&empty.data, 0o575);
    if !permissions_are_ignored(&empty.data) {
        empty.cmd().arg("doctor").assert().code(1).stdout(
            predicate::str::contains("data directory")
                .and(predicate::str::contains("0575"))
                .and(predicate::str::contains("not writable")),
        );
    }
}

#[cfg(unix)]
#[test]
fn hook_uses_id_for_path_and_survives_fifo_lock() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let sandbox = Sandbox::new();
    let project = sandbox.project("alpha");
    sandbox.add(&project);
    let config = sandbox.write_config("[general]\nhook = true\nhint = true\n");

    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .current_dir(&project)
        .arg("hook")
        .assert()
        .success();

    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    let uses: i64 = conn
        .query_row("SELECT use_count FROM projects", [], |row| row.get(0))
        .expect("use_count");
    assert_eq!(uses, 1);
    drop(conn);

    // Plant a FIFO at hook-visits.lock and visit an unindexed dir: hook must
    // exit 0 immediately without hanging.
    let unindexed = sandbox.project("unindexed");
    let lock = sandbox.data.join("hook-visits.lock");
    let raw = CString::new(lock.as_os_str().as_bytes()).unwrap();
    // SAFETY: fresh temp path.
    assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &config)
        .current_dir(&unindexed)
        .arg("hook")
        .assert()
        .success();
}

#[test]
fn goto_dash_ping_pongs_skips_stale_and_handles_nested_and_outside_projects() {
    let sandbox = Sandbox::new();

    // Empty index exits 1 with EmptyIndex.
    sandbox
        .cmd()
        .args(["goto", "-"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("no projects indexed yet"));

    let alpha = sandbox.project("alpha");
    let beta = sandbox.project("beta");
    sandbox.add(&alpha);
    sandbox.add(&beta);

    // Indexed but never used -> NoPreviousProject.
    sandbox
        .cmd()
        .args(["goto", "-"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("no previous project to jump to"));

    // Use alpha, then beta (beta newest).
    sandbox.cmd().args(["goto", "alpha"]).assert().success();
    sandbox.age_last_used("alpha", chrono::Duration::seconds(20));
    sandbox.cmd().args(["goto", "beta"]).assert().success();
    sandbox.age_last_used("beta", chrono::Duration::seconds(5));

    // Only beta used recently; from inside beta, `-` jumps to alpha.
    let beta_sub = beta.join("src");
    fs::create_dir_all(&beta_sub).unwrap();
    sandbox
        .cmd()
        .current_dir(&beta_sub)
        .args(["goto", "-"])
        .assert()
        .success()
        .stdout(format!("{}\n", alpha.display()));

    // --debug keeps stdout path-only and notes the previous project on stderr.
    sandbox
        .cmd()
        .current_dir(&alpha)
        .args(["--debug", "goto", "--no-track", "-"])
        .assert()
        .success()
        .stdout(format!("{}\n", beta.display()))
        .stderr(predicate::str::contains("debug: previous project -> beta"));

    // --no-track must not bump beta's use_count above 1.
    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    let beta_uses: i64 = conn
        .query_row(
            "SELECT use_count FROM projects WHERE name = 'beta'",
            [],
            |row| row.get(0),
        )
        .expect("use_count");
    assert_eq!(beta_uses, 1);
    drop(conn);

    // Outside any indexed project: `-` picks the most recently used project (alpha).
    sandbox
        .cmd()
        .current_dir(&sandbox.projects)
        .args(["goto", "-"])
        .assert()
        .success()
        .stdout(format!("{}\n", alpha.display()));

    // Nested indexed projects: standing inside inner jumps back to outer.
    let outer = sandbox.project("work");
    let inner = outer.join("sub");
    fs::create_dir_all(&inner).unwrap();
    sandbox.add(&outer);
    sandbox.add(&inner);
    sandbox.age_last_used("alpha", chrono::Duration::seconds(30));
    sandbox.age_last_used("beta", chrono::Duration::seconds(40));
    sandbox.cmd().args(["goto", "work"]).assert().success();
    sandbox.age_last_used("work", chrono::Duration::seconds(2));
    sandbox.cmd().args(["goto", "sub"]).assert().success();
    sandbox
        .cmd()
        .current_dir(&inner)
        .args(["goto", "-"])
        .assert()
        .success()
        .stdout(format!("{}\n", outer.display()));

    // Stale intermediate candidate is skipped for the next existing used project.
    let gamma = sandbox.project("gamma");
    sandbox.add(&gamma);
    sandbox.age_last_used("work", chrono::Duration::seconds(5));
    sandbox.cmd().args(["goto", "gamma"]).assert().success();
    sandbox.age_last_used("gamma", chrono::Duration::seconds(1));
    fs::remove_dir_all(&gamma).unwrap();
    sandbox
        .cmd()
        .current_dir(&inner)
        .args(["goto", "-"])
        .assert()
        .success()
        .stdout(format!("{}\n", outer.display()));

    // All previously used candidates vanished -> StaleDirectory.
    let solo = Sandbox::new();
    let gone = solo.project("gone");
    solo.add(&gone);
    solo.cmd().args(["goto", "gone"]).assert().success();
    fs::remove_dir_all(&gone).unwrap();
    solo.cmd()
        .current_dir(&solo.projects)
        .args(["goto", "-"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("directory no longer exists"));
}

#[test]
fn goto_dash_fails_closed_on_planted_relative_path() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.project("alpha");
    sandbox.add(&alpha);
    sandbox.cmd().args(["goto", "alpha"]).assert().success();

    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    conn.execute("UPDATE projects SET path = '..'", []).unwrap();
    drop(conn);

    sandbox
        .cmd()
        .current_dir(&sandbox.projects)
        .args(["goto", "-"])
        .assert()
        .failure()
        .code(1)
        .stdout(predicate::str::is_empty())
        .stderr(predicate::str::contains("absolute path"));
}

#[test]
fn bash_wrapper_supports_ocd_dash_and_no_track_and_cmd_dash() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.project("alpha");
    let beta = sandbox.project("beta");
    sandbox.add(&alpha);
    sandbox.add(&beta);

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_overdosecd"));
    let bin_dir = bin.parent().expect("bin dir");
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // No previous project yet: `ocd -` fails with exit 1 and stderr message.
    let output = sandbox
        .shell_cmd("bash", &path_env)
        .args(["-c", r#"eval "$(overdosecd init bash)"; ocd -"#])
        .output()
        .expect("bash");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no previous project"),
        "stderr was {:?}",
        String::from_utf8_lossy(&output.stderr)
    );

    sandbox.cmd().args(["goto", "alpha"]).assert().success();
    sandbox.age_last_used("alpha", chrono::Duration::seconds(10));
    sandbox.cmd().args(["goto", "beta"]).assert().success();

    // `ocd -` changes PWD; `ocd --no-track -` jumps back without recording.
    let output = sandbox
        .shell_cmd("bash", &path_env)
        .current_dir(&beta)
        .args([
            "-c",
            r#"eval "$(overdosecd init bash)"; ocd - && echo "1:$PWD" && ocd --no-track - && echo "2:$PWD" && ocd --cmd - && echo "3:$PWD""#,
        ])
        .output()
        .expect("bash");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("1:{}\n", alpha.display())),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("2:{}\n", beta.display())),
        "{stdout}"
    );
    // `ocd --cmd -` prints alpha's path and does NOT cd away from beta.
    assert!(
        stdout.contains(&format!("{}\n3:{}\n", alpha.display(), beta.display())),
        "{stdout}"
    );

    // `--no-track` really recorded nothing: beta stays at the one jump from
    // the setup above, and alpha has the `ocd -` jump.
    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    let count = |name: &str| -> i64 {
        conn.query_row(
            "SELECT use_count FROM projects WHERE name = ?1",
            [name],
            |row| row.get(0),
        )
        .expect("use_count")
    };
    // alpha: setup goto + `ocd -` + `ocd --cmd -` (plain goto records too).
    assert_eq!(
        count("alpha"),
        3,
        "`ocd -` and `ocd --cmd -` recorded alpha"
    );
    assert_eq!(count("beta"), 1, "`ocd --no-track -` recorded nothing");
}

#[test]
fn zsh_wrapper_supports_dash_goto_and_completion() {
    if !has_shell("zsh") {
        return;
    }
    let sandbox = Sandbox::new();
    let alpha = sandbox.project("alpha");
    let beta = sandbox.project("beta");
    sandbox.add(&alpha);
    sandbox.add(&beta);
    sandbox.cmd().args(["goto", "alpha"]).assert().success();
    sandbox.age_last_used("alpha", chrono::Duration::seconds(10));
    sandbox.cmd().args(["goto", "beta"]).assert().success();

    let bin = PathBuf::from(env!("CARGO_BIN_EXE_overdosecd"));
    let path_env = format!(
        "{}:{}",
        bin.parent().expect("bin dir").display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let script = r#"
autoload -Uz compinit
compinit -u 2>/dev/null
eval "$(overdosecd init zsh)"
print "COMP=${_comps[ocd]:-missing}"
ocd - && print "DASH:$PWD"
ocd --no-track - && print "BACK:$PWD"
ocd goto alpha && print "GOTO:$PWD"
ocd goto --no-track beta && print "GOTO_NOTRACK:$PWD"
ocd goto --help >/dev/null 2>&1
print "HELP:$?"
"#;
    let output = sandbox
        .shell_cmd("zsh", &path_env)
        .current_dir(&beta)
        .args(["-f", "-c", script])
        .output()
        .expect("zsh");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("COMP=_ocd\n"),
        "completion registered: {stdout}"
    );
    assert!(
        stdout.contains(&format!("DASH:{}\n", sandbox.canonical(&alpha))),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("BACK:{}\n", sandbox.canonical(&beta))),
        "{stdout}"
    );
    assert!(
        stdout.contains(&format!("GOTO:{}\n", sandbox.canonical(&alpha))),
        "ocd goto <name> must cd in zsh: {stdout}"
    );
    assert!(
        stdout.contains(&format!("GOTO_NOTRACK:{}\n", sandbox.canonical(&beta))),
        "ocd goto --no-track must forward the flag and cd: {stdout}"
    );
    assert!(
        stdout.contains("HELP:0\n"),
        "ocd goto --help must pass through: {stdout}"
    );

    // `ocd --no-track -` and `ocd goto --no-track beta` left beta at the
    // single setup jump.
    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    let beta_uses: i64 = conn
        .query_row(
            "SELECT use_count FROM projects WHERE name = 'beta'",
            [],
            |row| row.get(0),
        )
        .expect("use_count");
    assert_eq!(beta_uses, 1, "zsh --no-track recorded nothing");
}

#[test]
fn complete_worktree_branches_and_bash_colon_completion() {
    let sandbox = Sandbox::new();
    let repo = sandbox.project("repo");
    let wt_fix = sandbox.projects.join("repo-fix");
    let wt_det = sandbox.projects.join("repo-det");
    let wt_gone = sandbox.projects.join("repo-gone");
    let wt_bad = sandbox.projects.join("repo-bad");
    fs::create_dir_all(repo.join(".git/worktrees/fix")).unwrap();
    fs::create_dir_all(repo.join(".git/worktrees/det")).unwrap();
    fs::create_dir_all(repo.join(".git/worktrees/gone")).unwrap();
    fs::create_dir_all(repo.join(".git/worktrees/bad")).unwrap();
    fs::create_dir_all(&wt_fix).unwrap();
    fs::create_dir_all(&wt_det).unwrap();
    fs::create_dir_all(&wt_bad).unwrap();
    fs::write(repo.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    for (admin_name, checkout, branch) in [
        ("fix", &wt_fix, "ref: refs/heads/fix-login\n"),
        ("det", &wt_det, "0123456789abcdef0123456789abcdef01234567\n"),
        ("gone", &wt_gone, "ref: refs/heads/fix-gone\n"),
        // A legal git branch name with a shell metacharacter: completion
        // must quote it or readline pastes a command.
        ("bad", &wt_bad, "ref: refs/heads/fix;id\n"),
    ] {
        let admin = repo.join(".git/worktrees").join(admin_name);
        fs::write(
            admin.join("gitdir"),
            format!("{}\n", checkout.join(".git").display()),
        )
        .unwrap();
        fs::write(admin.join("HEAD"), branch).unwrap();
        if checkout.exists() {
            fs::write(
                checkout.join(".git"),
                format!("gitdir: {}\n", admin.display()),
            )
            .unwrap();
        }
    }
    sandbox.add(&repo);
    let spaced = sandbox.project("my app");
    sandbox.add(&spaced);

    // Works even with a broken config file (falls back to default matcher).
    let broken_cfg = sandbox.write_config("not valid = [toml");
    sandbox
        .cmd()
        .env("OVERDOSECD_CONFIG", &broken_cfg)
        .args(["complete", "--", "REPO:"])
        .assert()
        .success()
        .stdout("REPO:fix-login\nREPO:fix;id\nREPO:main\n");

    sandbox
        .cmd()
        .args(["complete", "--", "repo:fi"])
        .assert()
        .success()
        .stdout("repo:fix-login\nrepo:fix;id\n");

    // Live bash `_ocd` completion under default COMP_WORDBREAKS colon splitting.
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_overdosecd"));
    let bin_dir = bin.parent().expect("bin dir");
    let path_env = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let script = r#"
eval "$(overdosecd init bash)"
COMP_WORDS=(ocd repo :)
COMP_CWORD=2
COMP_LINE="ocd repo:"
COMP_POINT=${#COMP_LINE}
_ocd
printf "C1:<%s>\n" "${COMPREPLY[*]}"

COMP_WORDS=(ocd repo : fi)
COMP_CWORD=3
COMP_LINE="ocd repo:fi"
COMP_POINT=${#COMP_LINE}
_ocd
printf "C2:<%s>\n" "${COMPREPLY[*]}"

COMP_WORDS=(ocd --no-track repo : fi)
COMP_CWORD=4
COMP_LINE="ocd --no-track repo:fi"
COMP_POINT=${#COMP_LINE}
_ocd
printf "C3:<%s>\n" "${COMPREPLY[*]}"

COMP_WORDS=(ocd repo :)
COMP_CWORD=2
COMP_LINE="ocd repo :"
COMP_POINT=${#COMP_LINE}
_ocd
printf "C4:<%s>\n" "${COMPREPLY[*]}"

# A project name with a space must be quoted too.
COMP_WORDS=(ocd my)
COMP_CWORD=1
COMP_LINE="ocd my"
COMP_POINT=${#COMP_LINE}
_ocd
printf "C5:<%s>\n" "${COMPREPLY[*]}"
"#;
    let output = sandbox
        .shell_cmd("bash", &path_env)
        .args(["-c", script])
        .output()
        .expect("bash");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(concat!(r"C1:<fix-login fix\;id main>", "\n")),
        "hostile branch and space must be quoted: {stdout}"
    );
    assert!(
        stdout.contains(concat!(r"C2:<fix-login fix\;id>", "\n")),
        "{stdout}"
    );
    assert!(
        stdout.contains(concat!(r"C3:<fix-login fix\;id>", "\n")),
        "{stdout}"
    );
    assert!(stdout.contains("C4:<>\n"), "{stdout}");
    assert!(stdout.contains(concat!(r"C5:<my\ app>", "\n")), "{stdout}");
}

#[test]
fn list_filters_by_tag_and_pinned_and_rejects_bad_tags() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.project("alpha");
    let beta = sandbox.project("beta");
    let gamma = sandbox.project("gamma");
    fs::write(alpha.join("Cargo.toml"), "[package]").unwrap();
    fs::write(beta.join("Cargo.toml"), "[package]").unwrap();
    sandbox
        .cmd()
        .arg("add")
        .arg(&alpha)
        .args(["--tag", "rust", "--tag", "cli"])
        .assert()
        .success();
    sandbox
        .cmd()
        .arg("add")
        .arg(&beta)
        .args(["--tag", "rust"])
        .assert()
        .success();
    sandbox.add(&gamma);
    sandbox.cmd().args(["pin", "alpha"]).assert().success();
    sandbox.cmd().args(["goto", "alpha"]).assert().success();

    sandbox
        .cmd()
        .args(["list", "--tag", "RUST"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("alpha")
                .and(predicate::str::contains("beta"))
                .and(predicate::str::contains("gamma").not()),
        );

    sandbox
        .cmd()
        .args(["list", "--tag", "rust", "--tag", "cli"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("alpha")
                .and(predicate::str::contains("beta").not())
                .and(predicate::str::contains("gamma").not()),
        );

    sandbox
        .cmd()
        .args(["list", "--pinned"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("alpha")
                .and(predicate::str::contains("beta").not())
                .and(predicate::str::contains("gamma").not()),
        );

    let json_out = sandbox
        .cmd()
        .args([
            "list", "--pinned", "--tag", "rust", "--type", "rust", "--since", "7d", "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value = serde_json::from_slice(&json_out).expect("json");
    assert_eq!(parsed["projects"].as_array().unwrap().len(), 1);
    assert_eq!(parsed["projects"][0]["name"], "alpha");

    // Empty messages.
    sandbox
        .cmd()
        .args(["list", "--tag", "missing"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no projects tagged `missing`"));
    sandbox
        .cmd()
        .args(["list", "--pinned", "--tag", "missing"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "no projects matched the given filters",
        ));

    let empty = Sandbox::new();
    empty
        .cmd()
        .args(["list", "--pinned"])
        .assert()
        .success()
        .stdout(predicate::str::contains("no pinned projects"));

    // Invalid tags fail fast with exit 1.
    empty
        .cmd()
        .args(["list", "--tag", "bad\ntag"])
        .assert()
        .failure()
        .code(1);
    empty
        .cmd()
        .args(["list", "--tag", "   "])
        .assert()
        .failure()
        .code(1);
}

#[test]
fn bare_info_defaults_to_cwd_project_and_errors_outside() {
    let sandbox = Sandbox::new();
    sandbox
        .cmd()
        .arg("info")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("no projects indexed yet"));

    let alpha = sandbox.project("alpha");
    let nested = alpha.join("a/b");
    fs::create_dir_all(&nested).unwrap();
    sandbox.add(&alpha);

    sandbox
        .cmd()
        .current_dir(&alpha)
        .arg("info")
        .assert()
        .success()
        .stdout(
            predicate::str::contains("name:")
                .and(predicate::str::contains("alpha"))
                .and(predicate::str::contains("match:").not()),
        );

    sandbox
        .cmd()
        .current_dir(&nested)
        .arg("info")
        .assert()
        .success()
        .stdout(predicate::str::contains("alpha").and(predicate::str::contains("match:").not()));

    sandbox
        .cmd()
        .current_dir(&sandbox.projects)
        .arg("info")
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains(
            "current directory is not inside any indexed project",
        ));
}

#[test]
fn list_json_includes_notes_and_profiles() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.project("alpha");
    sandbox.add(&alpha);
    sandbox
        .cmd()
        .args(["note", "add", "alpha", "remember this"])
        .assert()
        .success();
    sandbox
        .cmd()
        .args(["profile", "env", "add", "alpha", "EDITOR=vim"])
        .assert()
        .success();
    sandbox
        .cmd()
        .args(["profile", "run", "set", "alpha", "echo hi"])
        .assert()
        .success();

    let out = sandbox
        .cmd()
        .args(["list", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let parsed: serde_json::Value = serde_json::from_slice(&out).expect("json");
    assert_eq!(parsed["projects"][0]["notes"][0], "remember this");
    assert_eq!(parsed["projects"][0]["env"]["EDITOR"], "vim");
    assert_eq!(parsed["projects"][0]["enter_cmd"], "echo hi");
}

#[test]
fn profile_env_remove_accepts_an_invalid_key() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.project("alpha");
    sandbox.add(&alpha);
    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    let planted = serde_json::json!({"BAD NAME": "value"}).to_string();
    conn.execute("UPDATE projects SET env = ?1", [planted])
        .unwrap();
    drop(conn);

    sandbox
        .cmd()
        .args(["profile", "env", "remove", "alpha", "BAD NAME"])
        .assert()
        .success()
        .stdout(predicate::str::contains("removed BAD NAME from"));

    let conn = rusqlite::Connection::open(sandbox.index_file()).expect("open db");
    let env: Option<String> = conn
        .query_row("SELECT env FROM projects WHERE name = 'alpha'", [], |row| {
            row.get(0)
        })
        .expect("env column");
    assert_eq!(env, None, "removing the last variable stores NULL");
}

#[test]
fn import_min_score_accepts_a_negative_value() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.project("alpha");
    let source = sandbox.root.join("autojump");
    fs::create_dir_all(&source).unwrap();
    fs::write(
        source.join("autojump.txt"),
        format!("5.0\t{}\n", alpha.display()),
    )
    .unwrap();

    sandbox
        .cmd()
        .env("AUTOJUMP_DATA_DIR", &source)
        .args(["import", "autojump", "--min-score", "-1", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("alpha"));
}

#[cfg(unix)]
#[test]
fn a_dangling_platform_config_symlink_is_reported() {
    let sandbox = Sandbox::new();
    let config_dir = sandbox.root.join("config").join("overdosecd");
    fs::create_dir_all(&config_dir).unwrap();
    std::os::unix::fs::symlink(
        sandbox.root.join("missing.toml"),
        config_dir.join("config.toml"),
    )
    .unwrap();

    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(predicate::str::contains(
            "symbolic link target does not exist",
        ));
    sandbox
        .cmd()
        .arg("list")
        .assert()
        .code(3)
        .stderr(predicate::str::contains(
            "symbolic link target does not exist",
        ));
}

#[cfg(unix)]
#[test]
fn doctor_flags_sidecar_and_migration_lock_permissions() {
    use std::os::unix::fs::PermissionsExt;

    let sandbox = Sandbox::new();
    fs::create_dir_all(&sandbox.data).unwrap();
    let files = [
        "projects.db-wal",
        "projects.db-shm",
        "projects.db-journal",
        "projects.json.migrate.lock",
    ];
    for name in files {
        let path = sandbox.data.join(name);
        fs::write(&path, "").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    }

    let output = sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8_lossy(&output);
    for name in files {
        assert!(
            text.contains(&format!("{name} is mode 0644")),
            "{name} permission not reported:\n{text}"
        );
    }
}

#[test]
fn doctor_treats_a_file_replacing_a_project_dir_as_stale() {
    let sandbox = Sandbox::new();
    let alpha = sandbox.project("alpha");
    sandbox.add(&alpha);
    fs::remove_dir_all(&alpha).unwrap();
    fs::write(&alpha, "not a directory").unwrap();

    sandbox
        .cmd()
        .arg("doctor")
        .assert()
        .code(1)
        .stdout(predicate::str::contains("stale: `alpha`"));
}
