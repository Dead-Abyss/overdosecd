mod cli;
mod config;
mod dirs;
mod discovery;
mod doctor;
mod enter;
mod error;
mod git;
mod hook;
mod import;
mod matcher;
mod migrate;
mod output;
mod paths;
mod project;
mod sanitize;
mod store;
mod theme;
mod time;
mod ui;

// Linux only: turn an unsupported target into one clear error instead of a
// pile of cfg fallout.
#[cfg(not(target_os = "linux"))]
compile_error!("overdosecd only supports Linux (see README.md)");

use std::collections::HashMap;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use chrono::Utc;
use clap::Parser;

use crate::cli::{
    AddArgs, Cli, Command, DoctorArgs, ImportArgs, ListArgs, NoteCommand, ProfileCommand,
    ProfileEnvCommand, ProfileRunCommand, RemoveArgs, ScanArgs, SortBy, TermCommand,
};
use crate::config::ColorMode;
use crate::error::{Error, Result};
use crate::matcher::MatcherConfig;
use crate::project::{Kind, Project, TermKind};
use crate::store::json::StoreFile;
use crate::store::sqlite::SqliteStore;

fn main() {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => std::process::exit(code),
        // Piping into `head` and friends is not an error worth reporting.
        Err(Error::Io(err)) if err.kind() == io::ErrorKind::BrokenPipe => std::process::exit(0),
        Err(err) => {
            let code = err.exit_code();
            // The error's Display already escapes every value; the funnel is a
            // second net for a renderer that slipped. Several variants are
            // multi-line by design (the ambiguity candidate list, the
            // `--force` hint), so this sink is the raw one — and it adds no
            // trailing newline, which the payload carries.
            if output::print_stderr(&format!("error: {err}\n")).is_err() {
                let _ = output::print_stderr_line("error: refusing to print an unsafe message");
            }
            std::process::exit(code);
        }
    }
}

/// Runs the command and returns the process exit code on success.
///
/// Only `doctor` reports anything but `0`; everything else either succeeds or
/// fails with an [`Error`].
fn run(cli: Cli) -> Result<i32> {
    // The cd hook and `enter` run inside every shell prompt/jump: a bad
    // `--data-dir`/`$OVERDOSECD_DATA_DIR` or unset `$HOME` warns once and
    // exits 0 instead of aborting the user's `cd` (or a `set -e` script).
    let data_dir = match paths::resolve_data_dir(cli.data_dir.as_deref()) {
        Ok(dir) => dir,
        Err(err) if matches!(cli.command, Command::Hook | Command::Enter { .. }) => {
            let _ = output::print_stderr_line(&format!("overdosecd: {err}"));
            return Ok(0);
        }
        Err(err) => return Err(err),
    };

    let location = config::locate(config::env_path(), config::platform_path());
    let (config, config_status) = config::load_status(&location);

    // The one-shot migration of a 0.2.0 `projects.json` runs before anything
    // touches the index. `doctor` and the shell-integration commands keep
    // going when it refuses (they must not break setup or a `cd`); every
    // other command stops with the reason.
    let lenient = matches!(
        cli.command,
        Command::Doctor(_)
            | Command::Complete { .. }
            | Command::Completions { .. }
            | Command::Hook
            | Command::Init { .. }
            | Command::Enter { .. }
    );
    match migrate::auto(&data_dir) {
        Ok(Some(migrate::Outcome::Migrated { projects, backup })) => {
            let noun = output::plural(projects, "project", "projects");
            let _ = output::print_stderr_line(&format!(
                "note: migrated {projects} {noun} from projects.json into projects.db \
                 (the original is kept as {})",
                sanitize::path(&backup)
            ));
        }
        Ok(_) => {}
        Err(err) if lenient => {
            let _ = output::print_stderr_line(&format!(
                "warning: could not migrate projects.json: {err}"
            ));
        }
        Err(err) => return Err(err),
    }

    let store = SqliteStore::new(paths::sqlite_file(&data_dir));

    // `doctor` reports an unreadable config instead of failing on it; every
    // other command stops at `config?` below. Either way the color mode follows
    // flag > $OVERDOSECD_COLOR > config file > auto.
    let configured = config
        .as_ref()
        .map_or(ColorMode::Auto, |config| config.general.color);
    let color_mode =
        match config::resolve_color(cli.color, config::env_color().as_deref(), configured) {
            Ok(mode) => mode,
            // The shell-integration commands must survive a typo in the
            // environment: completion, the `cd` hook, `init`, and `enter` cannot
            // be allowed to fail that way. Strict commands still exit 3.
            Err(_) if lenient => ColorMode::Auto,
            Err(err) => return Err(err),
        };
    config::apply_color(color_mode);

    // The palette is a renderer setting like the color mode: installed once
    // before any output. A config that did not parse keeps the defaults so
    // `doctor` can still report the problem; the lenient commands fall back
    // for the same reason as the color mode.
    let theme = match &config {
        Ok(config) => match theme::resolve(&config.theme, config::env_theme().as_deref()) {
            Ok(theme) => theme,
            Err(_) if lenient => theme::Theme::bleed(),
            Err(err) => return Err(err),
        },
        Err(_) => theme::Theme::bleed(),
    };
    theme::install(theme);

    // `init` and the cd hook only need the hook switches, so they read the
    // config leniently like `doctor`: a broken file falls back to defaults
    // (hook and hint off) instead of failing shell setup or a `cd`.
    let hooks = config
        .as_ref()
        .map_or(output::HookSettings::default(), |config| {
            output::HookSettings {
                record: config.general.hook,
                hint: config.general.hint,
                enter: config.general.hooks,
            }
        });

    match cli.command {
        Command::Doctor(args) => {
            let retired_storage = config
                .as_ref()
                .ok()
                .is_some_and(|config| config.storage.backend.is_some());
            cmd_doctor(&store, &data_dir, args, config_status, retired_storage)
        }
        // Completion runs on every TAB press and uses no strict config, so it
        // deliberately falls back to defaults on a broken config.
        Command::Complete { prefix } => {
            let defaults = config::Matching::default();
            let matching = config
                .as_ref()
                .map_or_else(|_| &defaults, |cfg| &cfg.matching);
            cmd_complete(&store, &prefix, &MatcherConfig::from(matching)).map(|()| 0)
        }
        // The hook runs on every `cd`; it is silent on success and always
        // exits 0 so it can never break the shell's cd.
        Command::Hook => {
            cmd_hook(&store, &data_dir, hooks);
            Ok(0)
        }
        // `enter` runs inside every wrapper jump; like the hook it is silent
        // unless a profile applies, and never fails the jump.
        Command::Enter { shell, path } => {
            if hooks.enter {
                enter::apply(shell, &path, &data_dir);
            }
            Ok(0)
        }
        Command::Init { shell } => {
            output::print(&output::init_script(shell, hooks))?;
            Ok(0)
        }
        // Static scripts need no settings; like `init`, they work with a
        // broken config.
        Command::Completions { shell } => {
            output::print(&output::completion_script(shell)).map(|()| 0)
        }
        command => {
            let config = config?;
            let matching = MatcherConfig::from(&config.matching);
            let debug = cli.debug;

            match command {
                Command::Add(args) => cmd_add(&store, args)?,
                Command::List(args) => cmd_list(&store, args)?,
                Command::Goto {
                    query,
                    confident,
                    no_track,
                } => cmd_goto(
                    &store,
                    &query.join(" "),
                    confident,
                    no_track,
                    &matching,
                    debug,
                )?,
                Command::Ui(args) => {
                    let options = ui::Options::resolve(&config.ui, args.query, args.no_track);
                    let context = ui::Context {
                        data_dir: &data_dir,
                        discovery: &config.discovery,
                    };
                    return ui::run(&store, &context, &matching, color_mode, &options);
                }
                Command::Info { query } => cmd_info(&store, &query, &matching, debug)?,
                Command::Remove(args) => cmd_remove(&store, args, &matching, debug)?,
                Command::Pin { query } => {
                    cmd_pin(&store, &query.join(" "), true, &matching, debug)?
                }
                Command::Unpin { query } => {
                    cmd_pin(&store, &query.join(" "), false, &matching, debug)?
                }
                Command::Rename { old, new, force } => {
                    cmd_rename(&store, &old, &new, force, &matching, debug)?
                }
                Command::Alias { action } => {
                    cmd_term(&store, action, TermKind::Alias, &matching, debug)?
                }
                Command::Tag { action } => {
                    cmd_term(&store, action, TermKind::Tag, &matching, debug)?
                }
                Command::Note { action } => cmd_note(&store, action, &matching, debug)?,
                Command::Profile { action } => cmd_profile(&store, action, &matching, debug)?,
                Command::Migrate => cmd_migrate(&data_dir)?,
                Command::Import(args) => cmd_import(&store, args)?,
                Command::Scan(args) => cmd_scan(&data_dir, &config.discovery, args)?,
                Command::Completions { .. } => {
                    unreachable!("completions is dispatched before the config load")
                }
                // Handled in the outer match, before the config is required.
                Command::Doctor(_) => unreachable!("doctor is dispatched before the config load"),
                Command::Complete { .. } => {
                    unreachable!("complete is dispatched before the config load")
                }
                Command::Hook => unreachable!("hook is dispatched before the config load"),
                Command::Init { .. } => unreachable!("init is dispatched before the config load"),
                Command::Enter { .. } => unreachable!("enter is dispatched before the config load"),
            }

            Ok(0)
        }
    }
}

fn cmd_add(store: &SqliteStore, args: AddArgs) -> Result<()> {
    let input = match args.path {
        Some(path) => path,
        None => std::env::current_dir()?,
    };
    let canonical = project::require_dir(&input, project::home_dir().as_deref())?;

    let provided_name = match args.name {
        Some(name) => Some(project::sanitize_value("project name", &name)?),
        None => None,
    };

    let aliases = sanitize_terms("alias", &args.alias)?;
    let tags = sanitize_terms("tag", &args.tag)?;
    let force = args.force;
    // Read `.git` before the lock: detection inside `BEGIN IMMEDIATE` would
    // block other terminals' writes.
    let meta = (
        project::GitInfo::detect(&canonical),
        project::kind_of(&canonical),
    );

    let message = store.update(move |projects| {
        project::insert(
            projects,
            canonical,
            provided_name,
            aliases,
            tags,
            force,
            meta,
        )
    })?;
    output::print_line(&message)
}

/// Validates and deduplicates repeated `--alias`/`--tag` values.
fn sanitize_terms(kind: &'static str, values: &[String]) -> Result<Vec<String>> {
    let mut terms = Vec::new();
    for value in values {
        project::reject_control_chars(kind, value)?;
        project::push_unique(&mut terms, value);
    }
    Ok(terms)
}

fn cmd_list(store: &SqliteStore, args: ListArgs) -> Result<()> {
    // Fail fast on a bad window or tag, before touching the index.
    let since = args
        .since
        .as_deref()
        .map(|raw| time::parse_since(raw, Utc::now()))
        .transpose()?;
    let mut tags = Vec::new();
    for raw in &args.tag {
        let clean = project::sanitize_value("tag", raw)?;
        project::push_unique(&mut tags, &clean);
    }

    // `list --json` exports the whole index (notes and profiles included);
    // the plain table shows neither, so it keeps the lean load.
    let mut projects = if args.json {
        store.load()?
    } else {
        store.load_lean()?
    };
    if let Some(cutoff) = since {
        projects.retain(|project| project.last_used_at.is_some_and(|when| when >= cutoff));
    }
    if let Some(kind) = args.kind {
        projects.retain(|project| project.kind == kind);
    }
    if args.pinned {
        projects.retain(|project| project.pinned);
    }
    if !tags.is_empty() {
        projects.retain(|project| {
            tags.iter().all(|want| {
                project
                    .tags
                    .iter()
                    .any(|have| have.eq_ignore_ascii_case(want))
            })
        });
    }
    sort_projects(&mut projects, args.sort);

    // One existence check per project per run: the flags decide both the
    // default hiding (missing directories are dropped) and the `!` markers.
    // A relative row is probed against `$PWD`, so it counts as missing.
    let missing: Vec<bool> = projects
        .iter()
        .map(|project| !project.path.is_absolute() || !project.path.exists())
        .collect();

    let (visible, visible_missing): (Vec<Project>, Vec<bool>) = projects
        .into_iter()
        .zip(missing)
        .filter(|(_, missing)| args.all || !missing)
        .unzip();

    if args.json {
        let file = StoreFile::new(visible);
        // Pretty JSON is multi-line by design; escape any dangerous character
        // (bidi, C1, DEL, invisibles) as `\uXXXX` so the JSON stays valid,
        // lossless, and safe for the output funnel.
        let mut body = escape_json_dangerous(&serde_json::to_string_pretty(&file)?);
        body.push('\n');
        output::print(&body)
    } else if visible.is_empty() {
        output::print_line(&empty_list_message(
            args.kind,
            args.since.as_deref(),
            &tags,
            args.pinned,
        ))
    } else {
        output::print(&output::format_projects_with_missing(
            &visible,
            &visible_missing,
            project::home_dir().as_deref(),
            output::terminal_width(),
        ))
    }
}

/// The message `list` prints when no projects survive filtering.
///
/// Preserves the dedicated wording when exactly one filter is active and uses
/// a combined message when multiple filter kinds are specified together.
fn empty_list_message(
    kind: Option<Kind>,
    since: Option<&str>,
    tags: &[String],
    pinned: bool,
) -> String {
    let active = usize::from(kind.is_some())
        + usize::from(since.is_some())
        + usize::from(!tags.is_empty())
        + usize::from(pinned);
    match active {
        0 => "no projects yet. run `overdosecd add <path>` to get started.".to_owned(),
        1 => {
            if let Some(kind) = kind {
                format!("no {} projects indexed", kind.label())
            } else if let Some(raw) = since {
                format!("no projects jumped to since {}", sanitize::text(raw.trim()))
            } else if pinned {
                "no pinned projects".to_owned()
            } else if tags.len() == 1 {
                format!("no projects tagged `{}`", sanitize::text(&tags[0]))
            } else {
                let list = tags
                    .iter()
                    .map(|tag| format!("`{}`", sanitize::text(tag)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("no projects with tags {list}")
            }
        }
        _ => "no projects matched the given filters".to_owned(),
    }
}

/// Escapes any terminal-dangerous character (except `\n`, which pretty JSON
/// uses for formatting) as JSON `\uXXXX` escapes, keeping valid lossless JSON.
fn escape_json_dangerous(raw: &str) -> String {
    if !raw
        .chars()
        .any(|ch| ch != '\n' && sanitize::is_dangerous(ch))
    {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch != '\n' && sanitize::is_dangerous(ch) {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Resolves a query to its best match. Under `--debug`, every ranked
/// candidate is printed to stderr first, so stdout stays untouched; the
/// ranking is computed once and reused for the winner.
fn resolve(
    projects: &[Project],
    query: &str,
    matching: &MatcherConfig,
    debug: bool,
) -> Result<matcher::Match> {
    if !debug {
        return matcher::best(query, projects, matching);
    }

    let ranked = matcher::rank(query, projects, matching);
    output::print_stderr(&output::format_debug(
        query,
        &ranked,
        project::home_dir().as_deref(),
    ))?;
    if projects.is_empty() {
        return Err(Error::EmptyIndex);
    }
    matcher::best_of_ranked(query, ranked, matching.ambiguity_margin)
}

/// Prints completion candidates, one per line; used by the shell completion
/// functions so `ocd <TAB>` offers the same values a jump would accept.
///
/// When `prefix` contains `:`, live worktree branches for the matched project
/// are checked first; otherwise ordinary completion runs with no extra git I/O.
fn cmd_complete(store: &SqliteStore, prefix: &str, matching: &MatcherConfig) -> Result<()> {
    let projects = store.load_lean()?;
    let worktree = worktree_completion_candidates(&projects, prefix, matching);
    let candidates = if worktree.is_empty() {
        matcher::completion_candidates(&projects, prefix)
    } else {
        worktree
    };
    for candidate in candidates {
        output::print_line(&candidate)?;
    }
    Ok(())
}

/// Live `<repo>:<branch>` completion candidates for `prefix`, mirroring
/// `cmd_goto`'s `rsplit_once(':')` lookup.
fn worktree_completion_candidates(
    projects: &[Project],
    prefix: &str,
    matching: &MatcherConfig,
) -> Vec<String> {
    let Some((repo, branch_prefix)) = prefix.rsplit_once(':') else {
        return Vec::new();
    };
    let repo_trimmed = repo.trim();
    if repo_trimmed.is_empty()
        || sanitize::contains_dangerous(repo)
        || sanitize::contains_dangerous(branch_prefix)
    {
        return Vec::new();
    }
    let Ok(found) = matcher::best(repo_trimmed, projects, matching) else {
        return Vec::new();
    };
    if !found.all_confident() || !found.path.is_absolute() || !found.path.exists() {
        return Vec::new();
    }

    let wanted = branch_prefix.to_lowercase();
    let mut branches: Vec<String> = worktree_branches(&projects[found.index].path)
        .into_iter()
        .filter(|name| {
            !sanitize::contains_dangerous(name) && name.to_lowercase().starts_with(&wanted)
        })
        .collect();
    branches.sort_by_cached_key(|name| (name.to_lowercase(), name.clone()));
    branches.dedup();
    branches
        .into_iter()
        .map(|name| format!("{repo}:{name}"))
        .collect()
}

/// Named branches from the project's current checkout and any existing sibling
/// worktrees (detached HEADs and vanished checkouts are omitted, matching
/// `worktree_for`).
fn worktree_branches(project: &Path) -> Vec<String> {
    let Some(git_dir) = git::git_dir(project) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    if let Some(git::Branch::Named(name)) = git::current_branch_in(&git_dir) {
        names.push(name);
    }
    for worktree in git::worktrees_in(&git_dir) {
        if worktree.path.exists()
            && let Some(git::Branch::Named(name)) = worktree.branch
        {
            names.push(name);
        }
    }
    names
}

/// The optional `cd` hook. Silent on success, at most one stderr line, and it
/// returns nothing so the caller always exits 0: it must never change what
/// the user's `cd` does.
fn cmd_hook(store: &SqliteStore, data_dir: &Path, hooks: output::HookSettings) {
    // A wrapper can linger in a shell after the config was turned off again.
    if !hooks.any() {
        return;
    }
    let warn = |message: String| {
        let _ = output::print_stderr_line(&format!("overdosecd: {message}"));
    };

    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    let Ok(current) = project::normalize(&cwd) else {
        return;
    };
    if let Some(raw) = current.to_str() {
        let id = match store.id_for_path(raw) {
            Ok(id) => id,
            Err(err) => {
                warn(format!("cd hook could not read the index: {err}"));
                return;
            }
        };
        if let Some(id) = id {
            if hooks.record
                && let Err(err) = store.record_use(&id, Utc::now())
            {
                warn(format!("cd hook could not record the jump: {err}"));
            }
            return;
        }
    }

    if !hooks.hint {
        return;
    }
    let path = hook::file_path(data_dir);
    // Two shells can cd at once; the lock covers the whole read-modify-write.
    // A contended lock loses this one visit instead of blocking the cd.
    let Some(_guard) = hook::lock(data_dir) else {
        warn("cd hook skipped the visit counter: could not lock the visit store".to_owned());
        return;
    };
    let mut visits = hook::Visits::load(&path).unwrap_or_default();
    let now = Utc::now();
    let Some(count) = visits.record_visit(&current, now) else {
        warn("cd hook skipped the visit counter: the path is not valid UTF-8".to_owned());
        return;
    };
    if visits.hint_due(&current, now) {
        visits.mark_hinted(&current, now);
        let name = project::default_name(&current)
            .map(|name| sanitize::text(&name))
            .unwrap_or_else(|_| sanitize::path(&current));
        let shown = output::shorten_home(&current, project::home_dir().as_deref());
        warn(format!(
            "`{name}` has {count} visits and is not indexed — add it with `ocd add \"{shown}\"`"
        ));
    }
    visits.prune(now);
    if let Err(err) = visits.save(&path) {
        warn(format!("cd hook could not save visit counters: {err}"));
    }
}

fn cmd_goto(
    store: &SqliteStore,
    query: &str,
    confident: bool,
    no_track: bool,
    matching: &MatcherConfig,
    debug: bool,
) -> Result<()> {
    let projects = store.load_lean()?;

    // `-` jumps to the most recently used project other than the one
    // containing `$PWD`. Checked before the worktree colon split and matcher
    // so it never reaches `resolve`.
    if query.trim() == "-" {
        return goto_previous(store, &projects, no_track, debug);
    }

    // `name:branch` targets a worktree of the matched project. It is a
    // separate, exact lookup: the colon form never reaches the matcher, so
    // scores, signals, and tie-breaks stay bit-identical.
    if let Some((repo, branch)) = query.rsplit_once(':') {
        let (repo, branch) = (repo.trim(), branch.trim());
        if !repo.is_empty()
            && !branch.is_empty()
            // The probe is not a resolution of the user's query: only the
            // fall-through below may print a debug listing.
            && let Ok(found) = resolve(&projects, repo, matching, false)
            && (!confident || found.all_confident())
            && let Some(path) = worktree_for(&projects[found.index].path, branch)
        {
            // Same absolute-path and existence rules as the normal path: a
            // registrations file can name a checkout that no longer exists.
            output::require_jump_path(&path)?;
            if !path.exists() {
                return Err(Error::StaleDirectory {
                    name: format!("{}:{branch}", found.name),
                    path,
                });
            }
            return output::print_jump_path(&path);
        }
    }

    let found = resolve(&projects, query, matching, debug)?;
    if confident && !found.all_confident() {
        // The caller decides what to do; `ocd` opens the picker prefilled.
        // Name the weak term, not the strongest one: `reason` is the winner's
        // class, and it may well be the confident label that was refused.
        let reason = found
            .terms
            .iter()
            .find(|hit| !hit.reason.is_confident())
            .map_or_else(|| found.reason.label(), |hit| hit.reason.label());
        return Err(Error::WeakMatch {
            query: query.trim().to_owned(),
            name: found.name.clone(),
            reason,
        });
    }
    output::require_jump_path(&found.path)?;
    if !found.path.exists() {
        return Err(Error::StaleDirectory {
            name: found.name,
            path: found.path,
        });
    }

    // The jump itself must never fail because of bookkeeping: print the path
    // first, then record usage and degrade lock or save failures to a warning.
    let id = projects[found.index].id.clone();
    output::print_jump_path(&found.path)?;

    if !no_track {
        let now = Utc::now();
        if let Err(err) = store.record_use(&id, now) {
            let _ = output::print_stderr_line(&format!("warning: could not record usage: {err}"));
        }
    }

    Ok(())
}

/// Jumps to the most recently used indexed project other than `current_id`.
///
/// Checks `output::require_jump_path` before `.exists()` so a planted relative,
/// non-UTF-8, or unsafe entry fails closed instead of being skipped.
fn goto_previous(
    store: &SqliteStore,
    projects: &[Project],
    no_track: bool,
    debug: bool,
) -> Result<()> {
    if projects.is_empty() {
        return Err(Error::EmptyIndex);
    }
    let current_id = std::env::current_dir()
        .ok()
        .and_then(|dir| project::normalize(&dir).ok())
        .and_then(|cwd| project::for_cwd(projects, &cwd))
        .map(|index| projects[index].id.as_str());
    let candidates = previous_project_indices(projects, current_id);
    if candidates.is_empty() {
        return Err(Error::NoPreviousProject);
    }

    for &index in &candidates {
        let project = &projects[index];
        output::require_jump_path(&project.path)?;
        if project.path.exists() {
            if debug {
                output::print_stderr_line(&format!(
                    "debug: previous project -> {} ({})",
                    sanitize::text(&project.name),
                    output::shorten_home(&project.path, project::home_dir().as_deref())
                ))?;
            }
            output::print_jump_path(&project.path)?;
            if !no_track {
                let now = Utc::now();
                if let Err(err) = store.record_use(&project.id, now) {
                    let _ = output::print_stderr_line(&format!(
                        "warning: could not record usage: {err}"
                    ));
                }
            }
            return Ok(());
        }
    }

    let first = &projects[candidates[0]];
    Err(Error::StaleDirectory {
        name: first.name.clone(),
        path: first.path.clone(),
    })
}

/// Indices of previously used projects excluding `current_id`, ordered most
/// recently used first.
fn previous_project_indices(projects: &[Project], current_id: Option<&str>) -> Vec<usize> {
    let mut indices: Vec<usize> = projects
        .iter()
        .enumerate()
        .filter(|(_, project)| {
            project.last_used_at.is_some() && current_id != Some(project.id.as_str())
        })
        .map(|(index, _)| index)
        .collect();
    indices.sort_by_cached_key(|&index| {
        let project = &projects[index];
        (
            std::cmp::Reverse(project.last_used_at),
            project.name.to_lowercase(),
            project.id.as_str(),
        )
    });
    indices
}

/// The path of the project's checkout or sibling worktree on `branch`, read
/// live: the current checkout first, then the registered siblings.
fn worktree_for(project: &Path, branch: &str) -> Option<PathBuf> {
    // Never probe `$PWD` on a planted relative row: `git_dir(".")` would
    // resolve against the current directory and hand back an absolute
    // sibling worktree path that then passes the jump guard.
    if !project.is_absolute() {
        return None;
    }
    let git_dir = git::git_dir(project)?;
    if matches!(
        git::current_branch_in(&git_dir),
        Some(git::Branch::Named(name)) if name == branch
    ) {
        return Some(project.to_path_buf());
    }
    git::worktrees_in(&git_dir)
        .into_iter()
        .find(
            |worktree| matches!(&worktree.branch, Some(git::Branch::Named(name)) if name == branch),
        )
        .map(|worktree| worktree.path)
}

fn cmd_info(
    store: &SqliteStore,
    query: &[String],
    matching: &MatcherConfig,
    debug: bool,
) -> Result<()> {
    let projects = store.load()?;
    let (project, match_line) = if query.is_empty() {
        if projects.is_empty() {
            return Err(Error::EmptyIndex);
        }
        let cwd = std::env::current_dir()?;
        let current = project::normalize(&cwd)?;
        let index = project::for_cwd(&projects, &current).ok_or(Error::NotInProject(current))?;
        (&projects[index], None)
    } else {
        let joined = query.join(" ");
        let found = resolve(&projects, &joined, matching, debug)?;
        (
            &projects[found.index],
            Some(format!("{} (score {})", found.reason.label(), found.score)),
        )
    };
    let dash = "-".to_owned();

    let created = project.created_at.format("%Y-%m-%d %H:%M UTC");
    let last_used = project.last_used_at.map_or_else(
        || "never".to_owned(),
        |when| {
            format!(
                "{} ({})",
                output::relative_time(when, Utc::now()),
                when.format("%Y-%m-%d %H:%M UTC")
            )
        },
    );

    // One table: the rows keep their order and wording, and a new field is a
    // new entry instead of another `print_line`.
    let mut rows: Vec<(&str, String)> = vec![
        ("name:", sanitize::text(&project.name)),
        ("id:", sanitize::text(&project.id)),
        ("path:", sanitize::path(&project.path)),
        ("aliases:", output::join_or_dash(&project.aliases)),
        ("tags:", output::join_or_dash(&project.tags)),
    ];
    for (index, note) in project.notes.iter().enumerate() {
        rows.push((
            if index == 0 { "notes:" } else { "" },
            format!("{}. {}", index + 1, sanitize::text(note)),
        ));
    }
    rows.extend([
        ("type:", project.kind.label().to_owned()),
        ("created:", created.to_string()),
        ("last used:", last_used),
        ("uses:", project.use_count.to_string()),
    ]);
    let history = store.recent_uses(&project.id, 5)?;
    if !history.is_empty() {
        rows.push(("history:", output::format_times(&history, Utc::now())));
    }
    rows.push((
        "pinned:",
        if project.pinned {
            theme::active().paint(theme::Role::Warn, "yes")
        } else {
            "no".to_owned()
        },
    ));
    if project.path.is_absolute()
        && let Some(git_dir) = git::git_dir(&project.path)
    {
        rows.push(("git:", theme::active().paint(theme::Role::Good, "yes")));
        let branch = git::current_branch_in(&git_dir)
            .map(git::Branch::label)
            .unwrap_or_else(|| dash.clone());
        rows.push(("branch:", sanitize::text(&branch)));
        let remote = git::read_remote_in(&git_dir)
            .map(|remote| format!("{} {}", remote.name, remote.url))
            .unwrap_or_else(|| dash.clone());
        rows.push(("remote:", sanitize::text(&remote)));
        for (index, worktree) in git::worktrees_in(&git_dir).iter().enumerate() {
            let branch = worktree
                .branch
                .clone()
                .map_or_else(|| dash.clone(), git::Branch::label);
            rows.push((
                if index == 0 { "worktrees:" } else { "" },
                format!(
                    "{} ({})",
                    sanitize::path(&worktree.path),
                    sanitize::text(&branch)
                ),
            ));
        }
    } else {
        rows.push(("git:", "no".to_owned()));
    }
    if let Some(line) = match_line {
        rows.push(("match:", line));
    }

    for (label, value) in &rows {
        output::print_line(&output::info_line(label, value))?;
    }
    Ok(())
}

fn cmd_remove(
    store: &SqliteStore,
    args: RemoveArgs,
    matching: &MatcherConfig,
    debug: bool,
) -> Result<()> {
    let projects = store.load_lean()?;
    let query = args.query.join(" ");
    let found = resolve(&projects, &query, matching, debug)?;
    let target = projects[found.index].clone();

    // Confirm before taking the lock; no index lock should be held while a
    // human decides.
    if !args.yes {
        if !io::stdin().is_terminal() {
            return Err(Error::ConfirmationRequired);
        }
        output::print_stderr(&format!(
            "remove `{}` ({})? [y/N] ",
            sanitize::text(&target.name),
            sanitize::path(&target.path)
        ))?;
        io::stderr().flush()?;
        let mut answer = String::new();
        io::stdin().read_line(&mut answer)?;
        let answer = answer.trim().to_lowercase();
        if answer != "y" && answer != "yes" {
            output::print_stderr_line("aborted")?;
            return Ok(());
        }
    }

    // Re-verify by id under the lock: the project could have been removed by
    // another process since the unlocked resolution above.
    let message = store.update(move |projects| {
        match projects.iter().position(|project| project.id == target.id) {
            Some(index) => {
                let removed = projects.remove(index);
                Ok(format!(
                    "removed `{}` -> {}",
                    sanitize::text(&removed.name),
                    sanitize::path(&removed.path)
                ))
            }
            None => Err(Error::NoLongerIndexed(target.name.clone())),
        }
    })?;
    output::print_line(&message)
}

/// Resolves a query to `(id, name)` without locking; callers must re-verify
/// the id inside [`Store::update`] before mutating.
fn resolve_id(
    store: &SqliteStore,
    query: &str,
    matching: &MatcherConfig,
    debug: bool,
) -> Result<(String, String)> {
    // Resolution needs the base fields only; the mutation re-loads (with
    // notes and profiles) inside `update`.
    let projects = store.load_lean()?;
    let found = resolve(&projects, query, matching, debug)?;
    Ok((
        projects[found.index].id.clone(),
        projects[found.index].name.clone(),
    ))
}

fn cmd_pin(
    store: &SqliteStore,
    query: &str,
    pinned: bool,
    matching: &MatcherConfig,
    debug: bool,
) -> Result<()> {
    let (id, name) = resolve_id(store, query, matching, debug)?;

    let message = store.update(move |projects| {
        let project = project::revalidate(projects, &id, name)?;

        let verb = if pinned { "pinned" } else { "unpinned" };
        if project.pinned == pinned {
            return Ok(format!(
                "already {verb} `{}`",
                sanitize::text(&project.name)
            ));
        }
        project.pinned = pinned;
        Ok(format!("{verb} `{}`", sanitize::text(&project.name)))
    })?;
    output::print_line(&message)
}

fn cmd_rename(
    store: &SqliteStore,
    old: &str,
    new: &str,
    force: bool,
    matching: &MatcherConfig,
    debug: bool,
) -> Result<()> {
    let new = project::sanitize_value("project name", new)?;

    let (id, current_name) = resolve_id(store, old, matching, debug)?;

    let message = store.update(move |projects| {
        if !projects.iter().any(|project| project.id == id) {
            return Err(Error::NoLongerIndexed(current_name));
        }

        // Match doctor's and the matcher's case fold, not ASCII-only: names
        // differing only in non-ASCII case collide too.
        let lowered = new.to_lowercase();
        let collision = projects
            .iter()
            .find(|project| project.id != id && project.name.to_lowercase() == lowered)
            .map(|project| project.path.clone());

        if let Some(path) = &collision
            && !force
        {
            return Err(Error::NameTaken {
                name: new.clone(),
                path: path.clone(),
            });
        }

        let project = project::revalidate(projects, &id, current_name)?;

        let old_name = project.name.clone();
        project.name = new.clone();
        let old_name = sanitize::text(&old_name);
        let new = sanitize::text(&new);
        if collision.is_some() {
            Ok(format!(
                "renamed `{old_name}` -> `{new}` (another project is already named `{new}`)"
            ))
        } else {
            Ok(format!("renamed `{old_name}` -> `{new}`"))
        }
    })?;
    output::print_line(&message)
}

fn cmd_term(
    store: &SqliteStore,
    action: TermCommand,
    kind: TermKind,
    matching: &MatcherConfig,
    debug: bool,
) -> Result<()> {
    let (project, value, add) = match action {
        TermCommand::Add { project, term } => (project, term, true),
        TermCommand::Remove { project, term } => (project, term, false),
    };
    let value = project::sanitize_value(kind.label(), &value)?;

    let (id, name) = resolve_id(store, &project, matching, debug)?;

    let message = store.update(move |projects| {
        let project = project::revalidate(projects, &id, name)?;
        project::set_term(project, kind, &value, add)
    })?;
    output::print_line(&message)
}

/// The `note` subcommands: single-line memories attached to a project, on the
/// resolve-outside-the-lock → re-verify-by-id pattern the other mutations use.
fn cmd_note(
    store: &SqliteStore,
    action: NoteCommand,
    matching: &MatcherConfig,
    debug: bool,
) -> Result<()> {
    match action {
        NoteCommand::List { project } => {
            // The notes live in the full load; resolve against it once
            // instead of loading the index lean and then full.
            let projects = store.load()?;
            let found_index = resolve(&projects, &project, matching, debug)?.index;
            let found = &projects[found_index];
            if found.notes.is_empty() {
                return output::print_line(&format!(
                    "no notes on `{}`",
                    sanitize::text(&found.name)
                ));
            }
            let mut out = String::new();
            for (index, note) in found.notes.iter().enumerate() {
                out.push_str(&format!("{}. {}\n", index + 1, sanitize::text(note)));
            }
            output::print(&out)
        }
        NoteCommand::Add { project, text } => {
            let text = project::sanitize_value("note", &text)?;
            let (id, name) = resolve_id(store, &project, matching, debug)?;
            let message = store.update(move |projects| {
                let found = project::revalidate(projects, &id, name)?;
                Ok(project::add_note(found, text))
            })?;
            output::print_line(&message)
        }
        NoteCommand::Remove { project, index } => {
            let (id, name) = resolve_id(store, &project, matching, debug)?;
            let message = store.update(move |projects| {
                let found = project::revalidate(projects, &id, name)?;
                let count = found.notes.len();
                if index == 0 || index > count {
                    return Err(Error::InvalidValue(format!(
                        "note {index} does not exist (`{}` has {count})",
                        sanitize::text(&found.name)
                    )));
                }
                found.notes.remove(index - 1);
                Ok(format!(
                    "removed note {index} from `{}`",
                    sanitize::text(&found.name)
                ))
            })?;
            output::print_line(&message)
        }
    }
}

/// The `profile` subcommands: the explicit, user-authored entry profile that
/// `enter` applies on a wrapper jump. Imports and scans never write any of
/// this; only these commands do.
fn cmd_profile(
    store: &SqliteStore,
    action: ProfileCommand,
    matching: &MatcherConfig,
    debug: bool,
) -> Result<()> {
    match action {
        ProfileCommand::Show { project } => {
            // The profile lives in the full load; resolve against it once.
            let projects = store.load()?;
            let found_index = resolve(&projects, &project, matching, debug)?.index;
            let found = &projects[found_index];
            if found.env.is_empty() && found.enter_cmd.is_none() {
                return output::print_line(&format!(
                    "no profile on `{}`",
                    sanitize::text(&found.name)
                ));
            }
            let mut out = String::new();
            for (key, value) in &found.env {
                out.push_str(&format!(
                    "env {}={}\n",
                    sanitize::text(key),
                    sanitize::text(value)
                ));
            }
            if let Some(cmd) = &found.enter_cmd {
                out.push_str(&format!("run {}\n", sanitize::text(cmd)));
            }
            output::print(&out)
        }
        ProfileCommand::Env { action } => match action {
            ProfileEnvCommand::Add {
                project,
                assignment,
            } => {
                let Some((key, value)) = assignment.split_once('=') else {
                    return Err(Error::InvalidValue("expected KEY=VALUE".to_owned()));
                };
                if !enter::valid_env_name(key) {
                    return Err(Error::InvalidValue(format!(
                        "`{}` is not a valid environment variable name",
                        sanitize::text(key)
                    )));
                }
                project::reject_control_chars("environment value", value)?;
                let (key, value) = (key.to_owned(), value.to_owned());
                let (id, name) = resolve_id(store, &project, matching, debug)?;
                let message = store.update(move |projects| {
                    let found = project::revalidate(projects, &id, name)?;
                    found.env.insert(key.clone(), value);
                    Ok(format!("set {key} on `{}`", sanitize::text(&found.name)))
                })?;
                output::print_line(&message)
            }
            ProfileEnvCommand::Remove { project, key } => {
                // Removing does not export anything: a key flagged as
                // `InvalidEnvKey` by `doctor` must stay removable, so the
                // identifier check stays on `add` only. The key is escaped
                // wherever it is echoed back.
                let (id, name) = resolve_id(store, &project, matching, debug)?;
                let message = store.update(move |projects| {
                    let found = project::revalidate(projects, &id, name)?;
                    if found.env.remove(&key).is_none() {
                        return Err(Error::InvalidValue(format!(
                            "`{}` is not set on `{}`",
                            sanitize::text(&key),
                            sanitize::text(&found.name)
                        )));
                    }
                    Ok(format!(
                        "removed {} from `{}`",
                        sanitize::text(&key),
                        sanitize::text(&found.name)
                    ))
                })?;
                output::print_line(&message)
            }
        },
        ProfileCommand::Run { action } => match action {
            ProfileRunCommand::Set { project, command } => {
                let command = command.trim().to_owned();
                if command.is_empty() {
                    return Err(Error::InvalidValue(
                        "the command must not be empty".to_owned(),
                    ));
                }
                project::reject_control_chars("enter command", &command)?;
                let (id, name) = resolve_id(store, &project, matching, debug)?;
                let message = store.update(move |projects| {
                    let found = project::revalidate(projects, &id, name)?;
                    found.enter_cmd = Some(command);
                    Ok(format!(
                        "set the run-on-enter command on `{}`",
                        sanitize::text(&found.name)
                    ))
                })?;
                output::print_line(&message)
            }
            ProfileRunCommand::Clear { project } => {
                let (id, name) = resolve_id(store, &project, matching, debug)?;
                let message = store.update(move |projects| {
                    let found = project::revalidate(projects, &id, name)?;
                    let name = sanitize::text(&found.name);
                    if found.enter_cmd.take().is_none() {
                        return Ok(format!("no run-on-enter command on `{name}`"));
                    }
                    Ok(format!("cleared the run-on-enter command on `{name}`"))
                })?;
                output::print_line(&message)
            }
        },
    }
}

/// Imports a legacy `projects.json` into `projects.db` on request; startup
/// does this automatically, so the command is for seeing the outcome by hand.
fn cmd_migrate(data_dir: &Path) -> Result<()> {
    match migrate::run(data_dir)? {
        migrate::Outcome::Migrated { projects, backup } => {
            let noun = output::plural(projects, "project", "projects");
            let backup_name = backup
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| backup.display().to_string());
            output::print_line(&format!(
                "migrated {projects} {noun} to {} (projects.json kept as {})",
                sanitize::path(&paths::sqlite_file(data_dir)),
                sanitize::text(&backup_name)
            ))
        }
        migrate::Outcome::AlreadyMigrated { db } => output::print_line(&format!(
            "already migrated: {} is present",
            sanitize::path(&db)
        )),
    }
}

/// Imports another jumper's store: one planning pass against a snapshot, then
/// one locked update that re-verifies every path (vanished or racy entries are
/// reported, never resurrected).
fn cmd_import(store: &SqliteStore, args: ImportArgs) -> Result<()> {
    let home = project::home_dir();
    let path = import::resolve_path(args.source)?;
    let parsed = import::parse_at(args.source, &path)?;
    let projects = store.load_lean()?;
    let mut plan = import::plan(
        &parsed,
        &projects,
        home.as_deref(),
        args.min_score,
        args.limit,
        !args.dry_run,
    );

    if args.dry_run {
        let mut rows = projects.clone();
        rows.extend(import::preview(&plan)?);
        // Same order and table as a `list` run would show afterwards.
        sort_projects(&mut rows, None);
        let missing: Vec<bool> = rows
            .iter()
            .map(|project| !project.path.is_absolute() || !project.path.exists())
            .collect();
        let width = output::terminal_width();
        output::print(&output::format_projects_with_missing(
            &rows,
            &missing,
            home.as_deref(),
            width,
        ))?;
        return output::print_line(&import::summary(&plan, true));
    }

    let (imported, raced, failed) =
        store.update(|projects| Ok(import::apply(projects, &plan.to_add)))?;
    if raced > 0 {
        plan.existing += raced;
    }
    if failed > 0 {
        plan.failed += failed;
    }
    if raced > 0 || failed > 0 {
        plan.to_add.truncate(imported);
    }
    output::print_line(&import::summary(&plan, false))
}

/// Previews explicit roots: the same bounded walk and options as the home
/// scan, printed best-first, writing neither the cache nor the index.
fn cmd_scan_roots(
    roots: &[PathBuf],
    settings: &config::Discovery,
    max_depth: Option<u16>,
) -> Result<()> {
    let home = project::home_dir();
    let mut options = settings.scan_options();
    if let Some(depth) = max_depth {
        options.max_depth = depth;
    }

    let mut out = String::new();
    let mut total = 0usize;
    let mut projects = 0usize;
    for root in roots {
        let root = project::require_dir(root, home.as_deref())?;
        let mut dirs = discovery::scan(&root, &options);
        discovery::best_first(&mut dirs);
        for dir in &dirs {
            let shown = output::shorten_home(&dir.path, home.as_deref());
            if dir.project_like {
                out.push_str(&format!("{shown} (project)\n"));
            } else {
                out.push_str(&format!("{shown}\n"));
            }
        }
        total += dirs.len();
        projects += dirs.iter().filter(|dir| dir.project_like).count();
    }
    let noun = output::plural(total, "directory", "directories");
    out.push_str(&format!("{total} {noun} ({projects} project-like)\n"));
    output::print(&out)
}

fn cmd_scan(data_dir: &Path, settings: &config::Discovery, args: ScanArgs) -> Result<()> {
    if !args.roots.is_empty() {
        return cmd_scan_roots(&args.roots, settings, args.max_depth);
    }
    let Some(home) = project::home_dir() else {
        return Err(Error::Storage(
            "could not determine the home directory".to_owned(),
        ));
    };
    let home_display = "~";
    let cache_path = discovery::cache_path(data_dir);

    if !args.refresh
        && !args.dry_run
        && let Some(cache) = discovery::load_cache(&cache_path)
        && !cache.is_stale(settings.ttl_hours, Utc::now())
    {
        let noun = output::plural(cache.dirs.len(), "directory", "directories");
        let age = output::relative_time(cache.scanned_at, Utc::now());
        return output::print_line(&format!(
            "home cache is fresh: {} {noun} scanned {age}; pass --refresh to rescan",
            cache.dirs.len()
        ));
    }

    let mut options = settings.scan_options();
    if let Some(depth) = args.max_depth {
        options.max_depth = depth;
    }

    let started = std::time::Instant::now();
    let dirs = discovery::scan(&home, &options);
    let elapsed = started.elapsed();
    let count = dirs.len();
    let projects = dirs.iter().filter(|dir| dir.project_like).count();
    let noun = output::plural(count, "directory", "directories");
    let project_noun = output::plural(projects, "project", "projects");

    if args.dry_run {
        return output::print_line(&format!(
            "would cache {count} {noun} under {home_display} ({projects} {project_noun}) in {elapsed:?}"
        ));
    }

    discovery::save_cache(&cache_path, &discovery::Cache::new(dirs, Utc::now()))?;
    output::print_line(&format!(
        "cached {count} {noun} under {home_display} ({projects} {project_noun}) in {elapsed:?}"
    ))
}

fn cmd_doctor(
    store: &SqliteStore,
    data_dir: &Path,
    args: DoctorArgs,
    config_status: config::Status,
    retired_storage: bool,
) -> Result<i32> {
    let index_path = paths::sqlite_file(data_dir);

    if args.refresh {
        // Detect outside the lock, apply inside it by id-and-path re-verify:
        // `.git` reads under `BEGIN IMMEDIATE` would block other terminals.
        let snapshot = store.load_lean()?;
        let detected: Vec<_> = snapshot
            .iter()
            .filter(|project| project.path.is_absolute() && project.path.exists())
            .map(|project| {
                (
                    project.id.clone(),
                    project.path.clone(),
                    project::GitInfo::detect(&project.path),
                    project::kind_of(&project.path),
                )
            })
            .collect();
        let (total, changed) = store.update(move |projects| {
            let mut changed = 0;
            let detected: HashMap<&str, (&Path, &Option<project::GitInfo>, project::Kind)> =
                detected
                    .iter()
                    .map(|(id, path, git, kind)| (id.as_str(), (path.as_path(), git, *kind)))
                    .collect();
            // One lookup per project instead of scanning `detected` each time
            // (the old pass was O(n²) on a large index).
            for project in projects.iter_mut() {
                let Some((path, git, kind)) = detected.get(project.id.as_str()) else {
                    // Removed while planning; the next run sees it.
                    continue;
                };
                if project.path != *path {
                    // Repathed while planning; the next run sees it.
                    continue;
                }
                if project.git != **git || project.kind != *kind {
                    project.git = (*git).clone();
                    project.kind = *kind;
                    changed += 1;
                }
            }
            Ok((projects.len(), changed))
        })?;
        if total == 0 {
            output::print_line("metadata: no projects indexed")?;
        } else if changed == 0 {
            let noun = output::plural(total, "project", "projects");
            output::print_line(&format!("metadata is up to date ({total} {noun})"))?;
        } else {
            output::print_line(&format!(
                "refreshed metadata: {changed} of {total} projects updated"
            ))?;
        }
    }

    // A symlinked index is an error for every command; `doctor` is the
    // diagnostic, so it reports the link and keeps inspecting the rest.
    let mut link_issues = Vec::new();
    let mut projects = match store.load() {
        Ok(projects) => projects,
        Err(Error::SymlinkedPath { path, .. }) => {
            link_issues.push(doctor::Issue::SymlinkedFile(path));
            Vec::new()
        }
        Err(err) => return Err(err),
    };

    if args.fix
        && projects
            .iter()
            .any(|project| project.path.is_absolute() && !project.path.is_dir())
    {
        if !io::stdin().is_terminal() {
            return Err(Error::FixRequiresTerminal);
        }

        // No lock while a human decides; the repairs are applied afterwards,
        // re-verifying by id under the lock.
        let repairs = {
            let stdin = io::stdin();
            let mut input = stdin.lock();
            let stderr = io::stderr();
            let mut prompt = stderr.lock();
            doctor::fix_session(
                &projects,
                project::home_dir().as_deref(),
                &mut input,
                &mut prompt,
            )?
        };
        if !repairs.is_empty() {
            let requested = repairs.len();
            let prepared = doctor::prepare_repairs(&repairs);
            let applied =
                store.update(|projects| Ok(doctor::apply_repairs(projects, &prepared)))?;
            output::print_line(&format!("repaired {applied} of {requested} stale projects"))?;
            projects = store.load()?;
        }
    }

    // The link was already reported by the load above; keep diagnosing.
    let schema = match store.schema_version() {
        Ok(schema) => schema,
        Err(Error::SymlinkedPath { .. }) => None,
        Err(err) => return Err(err),
    };
    let storage = match schema {
        Some(version) => format!("sqlite (schema v{version})"),
        None => "sqlite (no database yet)".to_owned(),
    };

    let mut report = doctor::inspect(data_dir, &projects);
    for issue in link_issues {
        if !report.issues.contains(&issue) {
            report.issues.push(issue);
        }
    }
    if let config::Status::Invalid { path, message } = &config_status {
        report.issues.push(doctor::Issue::ConfigProblem {
            path: path.clone(),
            message: message.clone(),
        });
    }
    if retired_storage {
        report.issues.push(doctor::Issue::DeprecatedStorageKey);
    }
    if let Some(cache) = discovery::load_cache(&discovery::cache_path(data_dir)) {
        output::print_line(&format!(
            "home cache: {} directories, scanned {}",
            cache.dirs.len(),
            output::relative_time(cache.scanned_at, Utc::now())
        ))?;
    }
    output::print(&output::format_doctor(
        &report,
        &index_path,
        projects.len(),
        project::home_dir().as_deref(),
        &config_status,
        &storage,
    ))?;

    Ok(if report.is_clean() { 0 } else { 1 })
}

fn sort_projects(projects: &mut [Project], sort: Option<SortBy>) {
    let sort = sort.unwrap_or(SortBy::Used);
    projects.sort_by_cached_key(|project| project::sort_key(project, sort));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Project;

    #[test]
    fn default_sort_pins_then_recent_then_name() {
        let mut pinned = Project::for_test("pinned", "/x/pinned");
        pinned.pinned = true;
        let mut recent = Project::for_test("recent", "/x/recent");
        recent.last_used_at = Some(Utc::now());
        let plain = Project::for_test("plain", "/x/plain");

        let mut projects = vec![plain, recent, pinned];
        sort_projects(&mut projects, None);
        let names: Vec<_> = projects
            .iter()
            .map(|project| project.name.as_str())
            .collect();
        assert_eq!(names, ["pinned", "recent", "plain"]);
    }

    #[test]
    fn explicit_sorts_ignore_pinning() {
        let mut b = Project::for_test("bravo", "/x/bravo");
        b.pinned = true;
        let a = Project::for_test("alpha", "/x/alpha");

        let mut projects = vec![b, a];
        sort_projects(&mut projects, Some(SortBy::Name));
        let names: Vec<_> = projects
            .iter()
            .map(|project| project.name.as_str())
            .collect();
        assert_eq!(names, ["alpha", "bravo"]);
    }

    #[test]
    fn json_output_escapes_dangerous_chars_and_round_trips() {
        let mut proj = Project::for_test("a\u{202e}b\u{9b}c\u{7f}d", "/tmp/test");
        proj.notes.push("n\u{200b}\u{feff}".to_owned());
        let file = StoreFile::new(vec![proj]);
        let raw = serde_json::to_string_pretty(&file).expect("serialize");
        let escaped = escape_json_dangerous(&raw);
        assert!(
            sanitize::foreign_escape_multiline(&escaped).is_none(),
            "output funnel accepts escaped JSON: {escaped:?}"
        );
        let parsed: StoreFile = serde_json::from_str(&escaped).expect("round-trip JSON");
        assert_eq!(parsed.projects[0].name, "a\u{202e}b\u{9b}c\u{7f}d");
        assert_eq!(parsed.projects[0].notes, vec!["n\u{200b}\u{feff}"]);
    }

    #[test]
    fn previous_project_indices_orders_recency_and_excludes_current() {
        let now = Utc::now();
        let mut a = Project::for_test("alpha", "/x/alpha");
        a.id = "id-a".to_owned();
        a.last_used_at = Some(now - chrono::Duration::seconds(30));
        let mut b = Project::for_test("beta", "/x/beta");
        b.id = "id-b".to_owned();
        b.last_used_at = Some(now);
        let mut c = Project::for_test("gamma", "/x/gamma");
        c.id = "id-c".to_owned();
        c.last_used_at = Some(now - chrono::Duration::seconds(10));
        let never = Project::for_test("never", "/x/never");

        let projects = vec![a, b, c, never];
        assert_eq!(
            previous_project_indices(&projects, Some("id-b")),
            vec![2, 0]
        );
        assert_eq!(previous_project_indices(&projects, None), vec![1, 2, 0]);
    }

    #[test]
    fn empty_list_message_preserves_single_and_combined_wording() {
        assert_eq!(
            empty_list_message(None, None, &[], false),
            "no projects yet. run `overdosecd add <path>` to get started."
        );
        assert_eq!(
            empty_list_message(Some(Kind::Go), None, &[], false),
            "no go projects indexed"
        );
        assert_eq!(
            empty_list_message(None, Some("\t7d\n"), &[], false),
            "no projects jumped to since 7d"
        );
        assert_eq!(
            empty_list_message(None, None, &[], true),
            "no pinned projects"
        );
        assert_eq!(
            empty_list_message(None, None, &["rust".to_owned()], false),
            "no projects tagged `rust`"
        );
        assert_eq!(
            empty_list_message(None, None, &["a".to_owned(), "b".to_owned()], false),
            "no projects with tags `a`, `b`"
        );
        assert_eq!(
            empty_list_message(Some(Kind::Rust), None, &["cli".to_owned()], true),
            "no projects matched the given filters"
        );
    }

    #[test]
    fn worktree_completion_candidates_resolves_live_branches_and_drops_unsafe() {
        let dir = tempfile::tempdir().expect("tempdir");
        let main = dir.path().join("repo");
        let wt_fix = dir.path().join("repo-fix");
        let wt_gone = dir.path().join("repo-gone");
        let wt_detached = dir.path().join("repo-det");
        let wt_bad = dir.path().join("repo-bad");
        std::fs::create_dir_all(main.join(".git/worktrees/fix")).unwrap();
        std::fs::create_dir_all(main.join(".git/worktrees/gone")).unwrap();
        std::fs::create_dir_all(main.join(".git/worktrees/det")).unwrap();
        std::fs::create_dir_all(main.join(".git/worktrees/bad")).unwrap();
        std::fs::create_dir_all(&wt_fix).unwrap();
        std::fs::create_dir_all(&wt_detached).unwrap();
        std::fs::create_dir_all(&wt_bad).unwrap();

        std::fs::write(main.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        for (admin_name, checkout, branch) in [
            ("fix", &wt_fix, "ref: refs/heads/fix-login\n"),
            ("gone", &wt_gone, "ref: refs/heads/fix-gone\n"),
            (
                "det",
                &wt_detached,
                "0123456789abcdef0123456789abcdef01234567\n",
            ),
            ("bad", &wt_bad, "ref: refs/heads/fix\u{1b}[31m\n"),
        ] {
            let admin = main.join(".git/worktrees").join(admin_name);
            std::fs::write(
                admin.join("gitdir"),
                format!("{}\n", checkout.join(".git").display()),
            )
            .unwrap();
            std::fs::write(admin.join("HEAD"), branch).unwrap();
            if checkout.exists() {
                std::fs::write(
                    checkout.join(".git"),
                    format!("gitdir: {}\n", admin.display()),
                )
                .unwrap();
            }
        }

        let projects = vec![Project::for_test("repo", main.to_str().expect("utf-8"))];
        let matching = MatcherConfig::DEFAULT;

        assert!(worktree_completion_candidates(&projects, "repo", &matching).is_empty());
        assert_eq!(
            worktree_completion_candidates(&projects, "REPO:", &matching),
            vec!["REPO:fix-login", "REPO:main"]
        );
        assert_eq!(
            worktree_completion_candidates(&projects, "repo:fi", &matching),
            vec!["repo:fix-login"]
        );
        assert!(worktree_completion_candidates(&projects, ":main", &matching).is_empty());
        assert!(worktree_completion_candidates(&projects, "repo:m\u{1b}", &matching).is_empty());

        let relative = vec![Project::for_test("repo", ".")];
        assert!(worktree_completion_candidates(&relative, "repo:", &matching).is_empty());
    }

    #[test]
    fn worktree_for_refuses_relative_rows() {
        assert!(worktree_for(Path::new("."), "main").is_none());
        assert!(worktree_for(Path::new("rel/dir"), "main").is_none());
    }
}
