//! The interactive picker.
//!
//! It draws a compact box inline, anchored where the cursor was (ratatui's
//! inline viewport) instead of taking over the screen: the scrollback and
//! whatever the user was reading stay visible, and the box is cleared on the
//! way out. Only the chosen path is written to stdout, so
//! `cd "$(overdosecd ui)"` keeps working.
//!
//! The interaction rules live in `picker.rs` (terminal-free, unit-tested);
//! this module owns the terminal, executes the picker's run actions against
//! the store, and fetches the data the detail pane shows.

mod actions;
mod backend;
mod picker;
mod render;

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use chrono::Utc;
use ratatui::backend::{Backend, ClearType};
use ratatui::crossterm::cursor;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use ratatui::{Terminal, TerminalOptions, Viewport};

use crate::config::{ColorMode, MouseMode, Ui};
use crate::discovery::{self, Dir};
use crate::doctor::{self, Issue, PreparedRepair};
use crate::error::{Error, Result};
use crate::git;
use crate::matcher::MatcherConfig;
use crate::migrate;
use crate::output;
use crate::project::{self, TermKind};
use crate::sanitize;
use crate::store::sqlite::SqliteStore;

use self::picker::{IssueRow, Outcome, Picker, RunAction, StaleRef};

/// Environment variables that mark a terminal multiplexer which handles the
/// mouse for its own pane UI.
const MULTIPLEXER_VARS: [&str; 3] = ["TMUX", "ZELLIJ", "STY"];

/// The resolved picker options.
pub struct Options {
    /// Height of the inline box in rows.
    pub height: u16,
    /// Draw a border around the box.
    pub border: bool,
    /// Capture the mouse (wheel scrolls, click selects).
    pub mouse: bool,
    /// Prefill the search box (from `ui --query`).
    pub query: Option<String>,
    /// Do not record the jump in usage statistics (`ui --no-track`).
    pub no_track: bool,
}

impl Options {
    /// Resolves the config and the command-line flags: mouse `auto` only
    /// turns on in a plain terminal, because capturing it suspends the
    /// multiplexer's own pane UI.
    pub fn resolve(ui: &Ui, query: Option<String>, no_track: bool) -> Self {
        Self {
            height: ui.height,
            border: ui.border,
            mouse: match ui.mouse {
                MouseMode::Always => true,
                MouseMode::Never => false,
                MouseMode::Auto => !in_multiplexer(),
            },
            query,
            no_track,
        }
    }
}

/// What the picker cannot know on its own: where the index lives, and how
/// the home fallback should behave.
pub struct Context<'a> {
    pub data_dir: &'a Path,
    pub discovery: &'a crate::config::Discovery,
}

/// What the picker exited with.
enum Selected {
    Project(usize),
    Home(PathBuf),
}

/// Runs the picker and returns the process exit code: `0` after a jump (the
/// path is on stdout by then), `1` when the user cancels.
pub fn run(
    store: &SqliteStore,
    context: &Context,
    matching: &MatcherConfig,
    color: ColorMode,
    options: &Options,
) -> Result<i32> {
    let projects = store.load()?;
    if projects.is_empty() && !context.discovery.home {
        return Err(Error::EmptyIndex);
    }

    let home = project::home_dir();
    let mut picker = Picker::new(projects, *matching);
    if let Some(query) = &options.query {
        // The wrapper passes the user's words through; the search box is a
        // renderer, so it gets the escaped form.
        picker.set_query(sanitize::text(query));
    }

    let picked = pick(
        store,
        context,
        &mut picker,
        home.as_deref(),
        colors_enabled(color),
        options,
    )?;

    let (path, record) = match picked {
        Some(Selected::Project(index)) => {
            let project = &picker.projects()[index];
            (project.path.clone(), Some(project.id.clone()))
        }
        Some(Selected::Home(path)) => (path, None),
        None => return Ok(1),
    };

    // Like `goto`: the jump itself must never fail because of bookkeeping, so
    // print the path first and degrade recording failures to a warning. And
    // like `goto`, the line is captured by `cd "$(…)"`: a relative,
    // non-UTF-8, or dangerous path is refused, never escaped.
    output::print_jump_path(&path)?;
    if let Some(id) = record
        && !options.no_track
        && let Err(err) = store.record_use(&id, Utc::now())
    {
        let _ = output::print_stderr_line(&format!("warning: could not record usage: {err}"));
    }
    Ok(0)
}

/// Renders the picker until Enter selects a project or the user cancels.
fn pick(
    store: &SqliteStore,
    context: &Context,
    picker: &mut Picker,
    home: Option<&Path>,
    color: bool,
    options: &Options,
) -> Result<Option<Selected>> {
    // Mouse tracking stays on until it is explicitly released, and a default
    // signal disposition would skip every `Drop`, leaving the shell with a
    // mouse-reporting terminal. Route TERM/INT/HUP through a flag and exit via
    // the normal cancel path so `Session::drop` always runs. Register before
    // `Session::enter` enables anything: a signal during startup must take the
    // cancel path too.
    let interrupted = Arc::new(AtomicBool::new(false));
    let terminate = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];
    for signal in terminate {
        let flag = Arc::clone(&interrupted);
        // SAFETY: the handler only stores into an atomic, which is
        // async-signal-safe; the registry keeps it registered for the
        // process and both `signal-hook` majors in the tree share it.
        unsafe {
            signal_hook_registry::register(signal, move || {
                flag.store(true, Ordering::Relaxed);
            })?;
        }
    }

    let mut session = Session::enter(options)?;
    picker.set_home_enabled(context.discovery.home);
    let mut scanner: Option<mpsc::Receiver<Vec<Dir>>> = None;

    let mut dirty = true;
    loop {
        if interrupted.load(Ordering::Relaxed) {
            return Ok(None);
        }
        // Redraw only when something visible changed: the pane/status updates
        // below report whether they touched the picker, and every event
        // marks the screen dirty. Poll timeouts alone repaint nothing.
        dirty |= refresh_details(store, picker);
        dirty |= load_home(context, picker, &mut scanner);
        if dirty {
            session
                .terminal
                .draw(|frame| render::draw(frame, picker, home, color, options.border))?;
            dirty = false;
        }

        // Wake up to pick up a finished scan or a signal; otherwise block
        // until there is input.
        let timeout = if scanner.is_some() {
            Duration::from_millis(150)
        } else {
            Duration::from_millis(200)
        };
        if !event::poll(timeout)? {
            continue;
        }
        dirty = true;

        match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => match picker.handle_key(key) {
                Outcome::Continue => {}
                Outcome::Cancel => return Ok(None),
                Outcome::Run(action) => {
                    if let Some(selected) = apply(store, context, picker, home, action)? {
                        return Ok(Some(selected));
                    }
                }
            },
            Event::Mouse(mouse) => {
                picker.handle_mouse(mouse);
            }
            Event::Paste(text) => picker.insert_text(&text),
            _ => {}
        }
    }
}

/// Loads the home-directory cache when the picker needs it, and refreshes it
/// in the background when it is older than the configured TTL. Returns
/// whether the picker changed and the screen must be redrawn.
fn load_home(
    context: &Context,
    picker: &mut Picker,
    scanner: &mut Option<mpsc::Receiver<Vec<Dir>>>,
) -> bool {
    // A finished background scan wins over anything else.
    if let Some(receiver) = scanner {
        match receiver.try_recv() {
            Ok(dirs) => {
                *scanner = None;
                let dirs = drop_data_dir(dirs, context.data_dir);
                picker.set_home_dirs(dirs.clone());
                let cache = discovery::Cache::new(dirs, Utc::now());
                if let Err(err) =
                    discovery::save_cache(&discovery::cache_path(context.data_dir), &cache)
                {
                    picker.set_status(format!("home cache not saved: {err}"), true);
                } else {
                    picker.set_status("home search updated", false);
                }
            }
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                *scanner = None;
                picker.set_status("home scan failed", true);
            }
        }
        return true;
    }

    if !picker.needs_home() {
        return false;
    }

    let cache_path = discovery::cache_path(context.data_dir);
    match discovery::load_cache(&cache_path) {
        Some(cache) => {
            let now = Utc::now();
            let stale = cache.is_stale(context.discovery.ttl_hours, now);
            picker.set_home_dirs(drop_data_dir(cache.dirs, context.data_dir));
            if stale {
                start_scan(context, picker, scanner);
            }
        }
        None => {
            // No cache yet: scan in the background, and mark the cache as
            // loaded with an empty list so the scan spawns only once.
            picker.set_home_dirs(Vec::new());
            start_scan(context, picker, scanner);
        }
    }
    true
}

/// Starts a background scan; the result is picked up by [`load_home`].
fn start_scan(
    context: &Context,
    picker: &mut Picker,
    scanner: &mut Option<mpsc::Receiver<Vec<Dir>>>,
) {
    let Some(root) = project::home_dir() else {
        return;
    };
    let options = context.discovery.scan_options();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let dirs = discovery::scan(&root, &options);
        let _ = sender.send(dirs);
    });
    *scanner = Some(receiver);
    picker.set_status("scanning home…", false);
}

/// Never offer overdosecd's own data directory as a place to jump to.
fn drop_data_dir(dirs: Vec<Dir>, data_dir: &Path) -> Vec<Dir> {
    // The walk carries canonical paths; canonicalize the filter so a `..`
    // or symlink spelling of the data dir still hides it.
    let data_dir = data_dir
        .canonicalize()
        .unwrap_or_else(|_| data_dir.to_path_buf());
    dirs.into_iter()
        .filter(|dir| !dir.path.starts_with(&data_dir))
        .collect()
}

/// Fetches the live data the detail pane shows (branch, recent jumps) when
/// the highlighted project changed; returns whether it did.
fn refresh_details(store: &SqliteStore, picker: &mut Picker) -> bool {
    let Some(id) = picker.details_request() else {
        return false;
    };
    let branch = picker
        .projects()
        .iter()
        .find(|project| project.id == id)
        .and_then(|project| {
            // A planted relative row must not probe `$PWD`'s `.git`.
            project
                .path
                .is_absolute()
                .then(|| git::current_branch(&project.path).map(git::Branch::label))
                .flatten()
        });
    let history = match store.recent_uses(&id, 5) {
        Ok(history) => history,
        Err(err) => {
            // An empty list would claim the project was never used; say what
            // actually happened.
            picker.set_status(error_status(&err), true);
            Vec::new()
        }
    };
    picker.set_details_info(id, branch, history);
    true
}

/// Executes one run action; `Ok(Some(selected))` means the picker should exit
/// with that selection.
fn apply(
    store: &SqliteStore,
    context: &Context,
    picker: &mut Picker,
    home: Option<&Path>,
    action: RunAction,
) -> Result<Option<Selected>> {
    match action {
        RunAction::Jump(index) => {
            let path = &picker.projects()[index].path;
            if let Some(status) = missing_target(path, home) {
                picker.set_status(status, true);
                return Ok(None);
            }
            Ok(Some(Selected::Project(index)))
        }
        RunAction::JumpHome { path } => {
            if let Some(status) = missing_target(&path, home) {
                picker.set_status(status, true);
                return Ok(None);
            }
            Ok(Some(Selected::Home(path)))
        }
        RunAction::Pin { ids, pinned } => {
            pin(store, picker, &ids, pinned);
            Ok(None)
        }
        RunAction::Add { path } => {
            add_project(store, picker, &path);
            Ok(None)
        }
        RunAction::Remove { ids } => {
            remove(store, context, picker, &ids);
            Ok(None)
        }
        RunAction::Rename { id, name, force } => {
            rename(store, picker, id, name, force);
            Ok(None)
        }
        RunAction::Term {
            kind,
            ids,
            value,
            add,
        } => {
            set_term(store, picker, kind, &ids, &value, add);
            Ok(None)
        }
        RunAction::AddNote { id, text } => {
            add_note(store, picker, &id, &text);
            Ok(None)
        }
        RunAction::Repath { id, path } => {
            repath(store, context, picker, &id, &path, home);
            Ok(None)
        }
        RunAction::Health => {
            health(store, context, picker);
            Ok(None)
        }
        RunAction::Migrate => {
            migrate_index(store, context, picker);
            Ok(None)
        }
    }
}

/// The "refused relative" or "vanished target" status for a jump, if invalid.
fn missing_target(path: &Path, home: Option<&Path>) -> Option<String> {
    if !path.is_absolute() {
        return Some(format!("refusing relative path: {}", sanitize::path(path)));
    }
    if project::is_live(path) {
        return None;
    }
    Some(format!(
        "directory no longer exists: {}",
        output::shorten_home(path, home)
    ))
}

/// The status for a batch mutation: "verb `name`" for one id, "verb N
/// projects" when all applied, "verb N of M projects" when some vanished.
fn batch_message(verb: &str, applied: usize, ids: &[String], single_name: &str) -> String {
    if applied == 1 && ids.len() == 1 {
        format!("{verb} `{single_name}`")
    } else if applied == ids.len() {
        format!("{verb} {applied} projects")
    } else {
        format!("{verb} {applied} of {} projects", ids.len())
    }
}

/// Pins or unpins every id in one update, reporting partial applications.
fn pin(store: &SqliteStore, picker: &mut Picker, ids: &[String], pinned: bool) {
    let result = store.update(|projects| {
        let mut applied = 0;
        for id in ids {
            if let Some(project) = projects.iter_mut().find(|project| &project.id == id) {
                project.pinned = pinned;
                applied += 1;
            }
        }
        Ok(applied)
    });

    match result {
        Ok(applied) => {
            let verb = if pinned { "pinned" } else { "unpinned" };
            let single = ids.first().map(|id| picker.name_of(id));
            let message = batch_message(verb, applied, ids, single.as_deref().unwrap_or_default());
            // Reload instead of flipping the in-memory copies: a row deleted
            // by another process would otherwise stay visible, pinned in memory.
            let preserve = picker.selected_project().map(|project| project.id.clone());
            if reload(store, picker, preserve.as_deref()) {
                picker.set_status(message, false);
            }
        }
        Err(err) => picker.set_status(error_status(&err), true),
    }
}

/// Removes every id in one update. When invoked from Health view, refreshes
/// the issue rows so deleted stale entries do not remain visible.
fn remove(store: &SqliteStore, context: &Context, picker: &mut Picker, ids: &[String]) {
    let in_health = picker.mode() == picker::Mode::Health;
    let repairs: Vec<PreparedRepair> = ids
        .iter()
        .map(|id| PreparedRepair::Remove { id: id.clone() })
        .collect();
    let result = store.update(move |projects| Ok(doctor::apply_repairs(projects, &repairs)));

    match result {
        Ok(applied) => {
            let single = ids.first().map(|id| picker.name_of(id));
            let message = batch_message(
                "removed",
                applied,
                ids,
                single.as_deref().unwrap_or_default(),
            );
            // A failed reload already put the store error in the status; a
            // success message must not overwrite it.
            if reload(store, picker, None) {
                if in_health {
                    picker.set_issues(health_rows(context, picker));
                }
                picker.set_status(message, false);
            }
        }
        Err(err) => picker.set_status(error_status(&err), true),
    }
}

/// Renames one project; a name collision asks for the force confirmation
/// instead of failing.
fn rename(store: &SqliteStore, picker: &mut Picker, id: String, name: String, force: bool) {
    let name = match project::sanitize_value("project name", &name) {
        Ok(name) => name,
        Err(err) => {
            picker.set_status(error_status(&err), true);
            return;
        }
    };

    let confirmed_id = id.clone();
    let target_name = name.clone();
    let result = store.update(move |projects| {
        if !projects.iter().any(|project| project.id == id) {
            return Err(Error::NoLongerIndexed(target_name));
        }

        let lowered = target_name.to_lowercase();
        let collision = projects
            .iter()
            .find(|project| project.id != id && project.name.to_lowercase() == lowered);
        if let Some(collision) = collision
            && !force
        {
            return Err(Error::NameTaken {
                name: target_name.clone(),
                path: collision.path.clone(),
            });
        }

        let project = project::revalidate(projects, &id, target_name.clone())?;
        let old_name = project.name.clone();
        project.name = target_name.clone();
        Ok(old_name)
    });

    match result {
        Ok(old_name) => {
            // The mutation is done; leaving the prompt open would re-send it
            // on a second Enter. Close it before the reload, whose error
            // status must then survive (and be the last word on failure).
            picker.set_mode(picker::Mode::Search);
            if reload(store, picker, Some(&confirmed_id)) {
                picker.set_status(format!("renamed `{old_name}` -> `{name}`"), false);
            }
        }
        Err(Error::NameTaken { name, .. }) => picker.ask_rename_force(confirmed_id, name),
        Err(err) => picker.set_status(error_status(&err), true),
    }
}

/// Adds or removes an alias / tag across one or more projects in one update.
fn set_term(
    store: &SqliteStore,
    picker: &mut Picker,
    kind: TermKind,
    ids: &[String],
    value: &str,
    add: bool,
) {
    let value = match project::sanitize_value(kind.label(), value) {
        Ok(value) => value,
        Err(err) => {
            picker.set_status(error_status(&err), true);
            return;
        }
    };

    if ids.len() == 1 {
        let id = ids[0].clone();
        let label = picker.name_of(&id);
        let result = store.update(move |projects| {
            let project = project::revalidate(projects, &id, label)?;
            project::set_term(project, kind, &value, add)
        });
        match result {
            Ok(message) => {
                // Close the prompt even when the reload fails: a second Enter
                // must not re-send a mutation that already happened.
                picker.set_mode(picker::Mode::Search);
                if reload(store, picker, None) {
                    picker.set_status(message, false);
                }
            }
            Err(err) => picker.set_status(error_status(&err), true),
        }
        return;
    }

    let result = store.update(|projects| {
        let mut applied = 0;
        for id in ids {
            let Some(project) = projects.iter_mut().find(|project| project.id == *id) else {
                continue;
            };
            if project::apply_term(project, kind, &value, add) == project::TermChange::Changed {
                applied += 1;
            }
        }
        Ok(applied)
    });

    match result {
        Ok(applied) => {
            let verb = if add {
                format!("added {} `{value}` to", kind.label())
            } else {
                format!("removed {} `{value}` from", kind.label())
            };
            let message = batch_message(&verb, applied, ids, "");
            picker.set_mode(picker::Mode::Search);
            if reload(store, picker, None) {
                picker.set_status(message, !add && applied == 0);
            }
        }
        Err(err) => picker.set_status(error_status(&err), true),
    }
}

/// Appends a single-line note to one project, closing the prompt on success
/// and reloading so the detail pane reflects the new note right away.
fn add_note(store: &SqliteStore, picker: &mut Picker, id: &str, text: &str) {
    let text = match project::sanitize_value("note", text) {
        Ok(text) => text,
        Err(err) => {
            picker.set_status(error_status(&err), true);
            return;
        }
    };

    let target_id = id.to_owned();
    let label = picker.name_of(id);
    let result = store.update(move |projects| {
        let project = project::revalidate(projects, &target_id, label)?;
        Ok(project::add_note(project, text))
    });

    match result {
        Ok(message) => {
            // Close the prompt immediately so a second Enter cannot append a
            // duplicate note if reloading fails.
            picker.set_mode(picker::Mode::Search);
            if reload(store, picker, Some(id)) {
                picker.set_status(message, false);
            }
        }
        Err(err) => picker.set_status(error_status(&err), true),
    }
}

/// Moves a stale project to a validated new path, detecting git/kind metadata
/// outside the store lock, closing the prompt, and refreshing Health rows.
fn repath(
    store: &SqliteStore,
    context: &Context,
    picker: &mut Picker,
    id: &str,
    raw: &str,
    home: Option<&Path>,
) {
    // Borrow the list for the validation only; a `to_vec()` deep-cloned every
    // project just to look at one id.
    let validated = doctor::validate_target(picker.projects(), id, raw, home);
    let path = match validated {
        Ok(path) => path,
        Err(err) => {
            picker.set_status(error_status(&err), true);
            return;
        }
    };

    let target_id = id.to_owned();
    let target_name = picker.name_of(id);
    let new_path = path.clone();
    let detected = (project::GitInfo::detect(&path), project::kind_of(&path));
    let result = store.update(move |projects| {
        // Distinguish a vanished row from a concurrent path collision instead
        // of reporting both as "no longer indexed".
        if let Some(other) = projects
            .iter()
            .find(|project| project.id != target_id && project.path == new_path)
        {
            return Err(Error::PathTaken(other.path.clone()));
        }
        let Some(project) = projects.iter_mut().find(|project| project.id == target_id) else {
            return Err(Error::NoLongerIndexed(target_name));
        };
        project.path = new_path;
        project.git = detected.0.clone();
        project.kind = detected.1;
        Ok(())
    });

    match result {
        Ok(()) => {
            // Close the prompt immediately so a second Enter cannot re-submit
            // even if reload fails.
            picker.set_mode(picker::Mode::Health);
            if reload(store, picker, Some(id)) {
                picker.set_issues(health_rows(context, picker));
                picker.set_status(
                    format!("relocated to {}", output::shorten_home(&path, home)),
                    false,
                );
            }
        }
        Err(err) => picker.set_status(error_status(&err), true),
    }
}

/// Runs the read-only doctor checks and returns rows for the Health view.
fn health_rows(context: &Context, picker: &Picker) -> Vec<IssueRow> {
    let home = project::home_dir();
    let issues = doctor::inspect(context.data_dir, picker.projects());
    issues
        .issues
        .iter()
        .map(|issue| issue_row(issue, home.as_deref()))
        .collect()
}

/// Runs the read-only doctor checks and shows them as a list.
fn health(store: &SqliteStore, context: &Context, picker: &mut Picker) {
    // Reload first: `r` and the palette entry must check the current index,
    // not the snapshot the picker was opened with.
    if !reload(store, picker, None) {
        return;
    }
    let rows = health_rows(context, picker);

    // Always replace the list, including with an empty one: a re-check after
    // a repair must not leave stale rows that `x` would act on.
    let empty = rows.is_empty();
    picker.set_issues(rows);
    if empty {
        picker.set_status("no problems found", false);
    }
}

/// One compact line per issue; stale projects keep their id so the health
/// view can relocate or remove them.
fn issue_row(issue: &Issue, home: Option<&Path>) -> IssueRow {
    let informational = |label: String| IssueRow { label, stale: None };

    match issue {
        Issue::StalePath { id, name, path } => IssueRow {
            label: format!(
                "stale `{}` -> {}",
                sanitize::text(name),
                output::shorten_home(path, home)
            ),
            stale: Some(StaleRef {
                id: id.clone(),
                path: path.clone(),
            }),
        },
        Issue::DuplicateName { name, count } => informational(format!(
            "{count} projects share the name `{}`",
            sanitize::text(name)
        )),
        Issue::QuarantineFile(path) => informational(format!(
            "quarantined index file: {}",
            output::shorten_home(path, home)
        )),
        Issue::StrayFile(path) => informational(format!(
            "leftover SQLite file: {}",
            output::shorten_home(path, home)
        )),
        Issue::LegacyJson { path } => informational(format!(
            "not migrated (projects.db already holds projects): {}",
            output::shorten_home(path, home)
        )),
        Issue::DeprecatedStorageKey => {
            informational("`[storage] backend` in the config is ignored".to_owned())
        }
        Issue::IndexPermissions { path, mode } => informational(format!(
            "index mode is {mode:o}, expected 600: {}",
            output::shorten_home(path, home)
        )),
        Issue::CachePermissions { path, mode } => informational(format!(
            "home cache mode is {mode:o}, expected 600: {}",
            output::shorten_home(path, home)
        )),
        Issue::VisitsPermissions { path, mode } => informational(format!(
            "visit store mode is {mode:o}, expected 600: {}",
            output::shorten_home(path, home)
        )),
        Issue::SidecarPermissions { path, mode } => informational(format!(
            "storage file mode is {mode:o}, expected 600: {}",
            output::shorten_home(path, home)
        )),
        Issue::RelativePath { name, path } => informational(format!(
            "relative path `{}` -> {} (must be absolute)",
            sanitize::text(name),
            output::shorten_home(path, home)
        )),
        Issue::InvalidEnvKey { project, key } => {
            informational(format!("invalid profile env key in {project:?}: {key:?}"))
        }
        Issue::DataDirNotWritable(path) => informational(format!(
            "the data directory is not writable: {}",
            output::shorten_home(path, home)
        )),
        Issue::DataDirPermissions { path, mode } => informational(format!(
            "data directory mode is {mode:o}, expected 700: {}",
            output::shorten_home(path, home)
        )),
        Issue::ControlInValue {
            project,
            field,
            value,
        } => informational(format!(
            "unsafe characters in {project:?} ({field}): {value:?} — rename or repath it"
        )),
        Issue::ConfigProblem { path, message } => informational(format!(
            "config problem in {}: {}",
            output::shorten_home(path, home),
            sanitize::text(message)
        )),
        Issue::SymlinkedFile(path) => informational(format!(
            "symbolic link where a store file belongs: {} (move it aside)",
            output::shorten_home(path, home)
        )),
    }
}

/// Runs `overdosecd migrate` from the palette and reloads the index so the
/// newly migrated projects appear in the list.
fn migrate_index(store: &SqliteStore, context: &Context, picker: &mut Picker) {
    let message = match migrate::run(context.data_dir) {
        Ok(migrate::Outcome::Migrated { projects, backup }) => {
            let backup_name = backup
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| backup.display().to_string());
            format!("migrated {projects} projects to projects.db (kept as {backup_name})")
        }
        Ok(migrate::Outcome::AlreadyMigrated { db }) => {
            format!("already migrated: {} is present", db.display())
        }
        Err(err) => {
            picker.set_status(error_status(&err), true);
            return;
        }
    };
    if reload(store, picker, None) {
        picker.set_status(message, false);
    }
}

/// Replaces the in-memory index from the store.
/// Reloads the index into the picker; reports whether it succeeded (a failed
/// load sets an error status and must not be overwritten by a success note).
fn reload(store: &SqliteStore, picker: &mut Picker, preserve: Option<&str>) -> bool {
    match store.load() {
        Ok(projects) => {
            picker.set_projects(projects, preserve);
            true
        }
        Err(err) => {
            picker.set_status(error_status(&err), true);
            false
        }
    }
}

/// Opens the controlling terminal. Stdout is deliberately not used: the
/// shell captures it with `$(...)`, so only the chosen path may be written
/// there. The read-write variant serves the cursor query, which has to read
/// the terminal's answer back.
fn open_tty(read: bool) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(read).write(true);
    if read {
        use std::os::unix::fs::OpenOptionsExt;
        // The cursor query must not block forever on a terminal that never
        // answers; its timeout is a deadline loop over non-blocking reads.
        // shortcut: Linux's O_NONBLOCK (0o4000) is hard-coded; the platform
        // is Linux-only by contract.
        options.custom_flags(0o4000);
    }
    options.open("/dev/tty").map_err(|_| Error::NoTerminal)
}

/// Whether the picker draws with color. `auto` means "a terminal is
/// available" (it is; the picker has one) unless `NO_COLOR` is set — unlike
/// `list`, stdout being piped must not turn the UI monochrome.
fn colors_enabled(mode: ColorMode) -> bool {
    match mode {
        ColorMode::Always => true,
        ColorMode::Never => false,
        // The empty string counts as unset, per the NO_COLOR convention.
        ColorMode::Auto => std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty()),
    }
}

/// `true` when the process runs inside a multiplexer that keeps the mouse for
/// its own pane UI (tmux, zellij, screen).
fn in_multiplexer() -> bool {
    in_multiplexer_with(|name| std::env::var(name).ok())
}

/// Testable variant of [`in_multiplexer`] with an injected environment.
fn in_multiplexer_with(lookup: impl Fn(&str) -> Option<String>) -> bool {
    MULTIPLEXER_VARS
        .iter()
        .any(|name| lookup(name).is_some_and(|value| !value.is_empty()))
}

/// The inline box height: the configured value, but never so tall that the
/// box hides the whole terminal (at least one row of context stays), and
/// never zero.
fn viewport_height(configured: u16, rows: u16) -> u16 {
    if rows <= 3 {
        return rows.max(1);
    }
    configured.clamp(3, rows - 1)
}

/// Adds `input` through the store and shows the result. On failure the add
/// prompt stays open so the path can be fixed.
fn add_project(store: &SqliteStore, picker: &mut Picker, input: &str) {
    let (message, name) = match add_path(store, input) {
        Ok(added) => added,
        Err(err) => {
            picker.set_status(error_status(&err), true);
            return;
        }
    };

    // Close the prompt before reloading: a failed load must not leave it open
    // for a second Enter to re-submit an add that already happened.
    picker.set_mode(picker::Mode::Search);
    match store.load() {
        Ok(projects) => {
            picker.set_projects(projects, None);
            picker.set_query(sanitize::text(&name));
            picker.set_status(message, false);
        }
        Err(err) => picker.set_status(error_status(&err), true),
    }
}

/// Expands `input` (leading `~` included), checks that it is an existing
/// directory, and inserts it; returns the message and the project name.
fn add_path(store: &SqliteStore, input: &str) -> Result<(String, String)> {
    let canonical = project::require_dir(Path::new(input.trim()), project::home_dir().as_deref())?;
    let name = project::default_name(&canonical)?;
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
            None,
            Vec::new(),
            Vec::new(),
            false,
            meta,
        )
    })?;
    Ok((message, name))
}

/// A single-line, picker-friendly rendering of an error (the status line has
/// no room for multi-line messages).
fn error_status(err: &Error) -> String {
    match err {
        Error::Duplicate { name, .. } => format!("already indexed as `{name}`"),
        other => other
            .to_string()
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned(),
    }
}

/// Which terminal modes were actually turned on, so cleanup only disables
/// those: never send `DisableMouseCapture` to a terminal where mouse capture
/// was never enabled (that would kill the enclosing tmux/editor's mouse).
#[derive(Clone, Copy, Default)]
struct TerminalModes {
    raw: bool,
    paste: bool,
    mouse: bool,
}

/// Leaves the enabled modes: escape disables and cursor show *before*
/// `disable_raw_mode()`, because re-enabling ECHO first lets in-flight mouse
/// bytes echo raw onto the shell prompt.
fn restore_modes(output: &mut File, modes: TerminalModes) {
    if modes.paste {
        let _ = execute!(output, DisableBracketedPaste);
    }
    if modes.mouse {
        let _ = execute!(output, DisableMouseCapture);
    }
    let _ = execute!(output, cursor::Show);
    if modes.raw {
        let _ = disable_raw_mode();
    }
}

/// Owns the terminal for the picker: raw mode, bracketed paste, optional
/// mouse capture, and the inline viewport.
///
/// `Drop` restores everything on every exit path, including a panic
/// mid-render: the box is erased from its top row down (nothing above it is
/// touched, so the shell's next prompt lands where the box was), raw mode and
/// the capture modes are left, and the cursor is shown.
struct Session {
    terminal: Terminal<backend::TtyBackend>,
    output: File,
    modes: TerminalModes,
}

impl Session {
    fn enter(options: &Options) -> Result<Self> {
        // Until the session exists, this guard undoes any partial setup.
        let mut pending = PendingRestore {
            output: Some(open_tty(false)?),
            modes: TerminalModes::default(),
        };

        enable_raw_mode()?;
        pending.modes.raw = true;
        execute!(pending.output(), EnableBracketedPaste)?;
        pending.modes.paste = true;

        let rows = ratatui::crossterm::terminal::size().map_or(24, |(_, rows)| rows);
        let backend = backend::TtyBackend::new(open_tty(false)?, open_tty(true)?);
        let terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(viewport_height(options.height, rows)),
            },
        )?;

        // Mouse capture starts only after the cursor query ran: with
        // mouse-motion tracking on, a 70-byte move burst filled the query's
        // report buffer and left a torn sequence queued as typed input.
        if options.mouse {
            execute!(pending.output(), EnableMouseCapture)?;
            pending.modes.mouse = true;
        }

        Ok(Self {
            terminal,
            output: pending.output.take().expect("still armed"),
            modes: pending.modes,
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Deliberately not `Terminal::clear()`: ratatui 0.30 snapshots the
        // cursor position, clears the viewport, and then moves the cursor back
        // to where the last frame left it - inside the erased box - so the
        // shell's next prompt lands a box-height below the `ocd` line. Erase
        // from the viewport origin downwards and leave the cursor there, which
        // is both what the old `clear()` contract promised and what the shell
        // needs. It also skips `Terminal::clear`'s blocking cursor query, so
        // the box is erased even on terminals that never answer `ESC [ 6 n`.
        let area = self.terminal.get_frame().area();
        let backend = self.terminal.backend_mut();
        let _ = backend.set_cursor_position(area.as_position());
        let _ = backend.clear_region(ClearType::AfterCursor);
        restore_modes(&mut self.output, self.modes);
    }
}

/// Undoes terminal setup when [`Session::enter`] fails before the session
/// owns the cleanup.
struct PendingRestore {
    output: Option<File>,
    modes: TerminalModes,
}

impl PendingRestore {
    fn output(&mut self) -> &mut File {
        self.output.as_mut().expect("pending restore is armed")
    }
}

impl Drop for PendingRestore {
    fn drop(&mut self) {
        if let Some(output) = &mut self.output {
            restore_modes(output, self.modes);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Project;
    use crate::ui::picker::{Mode, Picker};

    /// A fresh database seeded with `projects`, and the tempdir keeping it
    /// alive; SQLite is the only backend, so the tests run against a real
    /// store instead of an in-memory double.
    fn store_with(projects: Vec<Project>) -> (SqliteStore, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SqliteStore::new(dir.path().join("projects.db"));
        store.save(&projects).expect("seed the store");
        (store, dir)
    }

    fn project(name: &str, path: &str) -> Project {
        let mut project = Project::for_test(name, path);
        project.id = name.to_owned();
        project
    }

    fn picker_with(projects: Vec<Project>) -> Picker {
        Picker::new(projects, MatcherConfig::DEFAULT)
    }

    #[test]
    fn colors_follow_the_flag() {
        assert!(colors_enabled(ColorMode::Always));
        assert!(!colors_enabled(ColorMode::Never));
    }

    #[test]
    fn multiplexers_disable_mouse_auto() {
        assert!(!in_multiplexer_with(|_| None));
        assert!(in_multiplexer_with(|name| {
            (name == "TMUX").then(|| "/tmp/tmux-1000/default,1,0".to_owned())
        }));
        assert!(
            !in_multiplexer_with(|name| (name == "ZELLIJ").then(String::new)),
            "an empty value counts as unset"
        );
    }

    #[test]
    fn mouse_option_resolves_explicit_modes() {
        let always = Ui {
            mouse: MouseMode::Always,
            ..Ui::default()
        };
        assert!(Options::resolve(&always, None, false).mouse);

        let never = Ui {
            mouse: MouseMode::Never,
            ..Ui::default()
        };
        assert!(!Options::resolve(&never, None, false).mouse);
    }

    #[test]
    fn viewport_height_leaves_a_row_of_context() {
        assert_eq!(viewport_height(10, 24), 10);
        assert_eq!(viewport_height(100, 24), 23);
        assert_eq!(viewport_height(10, 4), 3);
        assert_eq!(viewport_height(10, 2), 2);
        assert_eq!(viewport_height(0, 0), 1);
    }

    #[test]
    fn duplicate_errors_render_on_one_line() {
        let err = Error::Duplicate {
            name: "alpha".into(),
            path: PathBuf::from("/x/alpha"),
        };
        assert_eq!(error_status(&err), "already indexed as `alpha`");
        assert!(!error_status(&Error::NoTerminal).contains('\n'));
    }

    #[test]
    fn add_path_inserts_a_real_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("alpha");
        std::fs::create_dir_all(&target).expect("create the target directory");
        let (store, _dir) = store_with(Vec::new());

        let (message, name) =
            add_path(&store, target.to_str().expect("utf-8 temp path")).expect("add");
        assert_eq!(name, "alpha");
        assert!(
            message.starts_with("added `alpha`"),
            "message was: {message}"
        );
        assert_eq!(store.load().expect("load").len(), 1);
    }

    #[test]
    fn add_path_rejects_missing_and_duplicate_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (store, _dir) = store_with(Vec::new());

        let missing = dir.path().join("missing");
        let err = add_path(&store, missing.to_str().unwrap()).expect_err("missing path");
        assert!(matches!(err, Error::MissingDirectory(_)));

        let file = dir.path().join("a-file");
        std::fs::write(&file, "not a directory").expect("write file");
        let err = add_path(&store, file.to_str().unwrap()).expect_err("a file is not a directory");
        assert!(matches!(err, Error::NotADirectory(_)));

        let target = dir.path().join("alpha");
        std::fs::create_dir_all(&target).expect("create the target directory");
        add_path(&store, target.to_str().unwrap()).expect("first add");
        let err = add_path(&store, target.to_str().unwrap()).expect_err("duplicate add");
        assert!(matches!(err, Error::Duplicate { .. }));
        assert_eq!(error_status(&err), "already indexed as `alpha`");
    }

    #[test]
    fn pin_updates_the_store_and_follows_the_row() {
        let (store, _dir) = store_with(vec![
            project("alpha", "/x/alpha"),
            project("beta", "/x/beta"),
        ]);
        let mut picker = picker_with(store.load().unwrap());
        assert_eq!(picker.selected_project().unwrap().name, "alpha");

        pin(&store, &mut picker, &["alpha".to_owned()], true);
        assert!(store.load().expect("load")[0].pinned);
        assert_eq!(
            picker.selected_project().expect("selection").name,
            "alpha",
            "the pinned row stays highlighted"
        );
        let status = picker.status().expect("status");
        assert_eq!(status.text, "pinned `alpha`");
        assert!(!status.error);

        pin(&store, &mut picker, &["alpha".to_owned()], false);
        assert!(!store.load().expect("load")[0].pinned);
        assert_eq!(picker.status().expect("status").text, "unpinned `alpha`");
    }

    #[test]
    fn pin_reports_partial_batches() {
        let (store, _dir) = store_with(vec![
            project("alpha", "/x/alpha"),
            project("beta", "/x/beta"),
        ]);
        let mut picker = picker_with(store.load().unwrap());

        pin(
            &store,
            &mut picker,
            &["alpha".to_owned(), "gone".to_owned()],
            true,
        );
        assert_eq!(
            picker.status().expect("status").text,
            "pinned 1 of 2 projects"
        );
    }

    #[test]
    fn remove_deletes_the_ids_and_reloads() {
        let dir = tempfile::tempdir().expect("tempdir");
        let discovery = crate::config::Discovery::default();
        let context = Context {
            data_dir: dir.path(),
            discovery: &discovery,
        };
        let (store, _dir) = store_with(vec![
            project("alpha", "/x/alpha"),
            project("beta", "/x/beta"),
            project("gamma", "/x/gamma"),
        ]);
        let mut picker = picker_with(store.load().unwrap());

        remove(
            &store,
            &context,
            &mut picker,
            &["alpha".to_owned(), "gamma".to_owned()],
        );
        assert_eq!(store.load().expect("load").len(), 1);
        assert_eq!(picker.projects().len(), 1);
        assert_eq!(picker.status().expect("status").text, "removed 2 projects");
    }

    #[test]
    fn remove_in_health_refreshes_issue_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
        let discovery = crate::config::Discovery::default();
        let context = Context {
            data_dir: dir.path(),
            discovery: &discovery,
        };
        let (store, _dir) = store_with(vec![project("alpha", "/x/gone")]);
        let mut picker = picker_with(store.load().unwrap());

        health(&store, &context, &mut picker);
        assert_eq!(picker.issues().len(), 1);
        remove(&store, &context, &mut picker, &["alpha".to_owned()]);
        assert_eq!(picker.mode(), Mode::Health);
        assert!(
            picker.issues().is_empty(),
            "deleted stale row must disappear from Health view"
        );
    }

    #[test]
    fn rename_reports_a_collision_and_force_renames() {
        let (store, _dir) = store_with(vec![
            project("alpha", "/x/alpha"),
            project("beta", "/x/beta"),
        ]);
        let mut picker = picker_with(store.load().unwrap());

        rename(
            &store,
            &mut picker,
            "alpha".to_owned(),
            "beta".to_owned(),
            false,
        );
        let confirm = picker.confirm().expect("collision asks for confirmation");
        assert!(confirm.message.contains("another project"));
        assert_eq!(store.load().expect("load")[0].name, "alpha");

        rename(
            &store,
            &mut picker,
            "alpha".to_owned(),
            "beta".to_owned(),
            true,
        );
        assert_eq!(store.load().expect("load")[0].name, "beta");
        assert_eq!(
            picker.status().expect("status").text,
            "renamed `alpha` -> `beta`"
        );
        assert_eq!(
            picker.mode(),
            Mode::Search,
            "a successful rename closes the prompt"
        );
    }

    #[test]
    fn terms_are_added_and_removed() {
        let (store, _dir) = store_with(vec![project("alpha", "/x/alpha")]);
        let mut picker = picker_with(store.load().unwrap());
        picker.set_mode(Mode::Prompt);

        set_term(
            &store,
            &mut picker,
            TermKind::Alias,
            &["alpha".to_owned()],
            "a",
            true,
        );
        assert_eq!(
            picker.status().expect("status").text,
            "added alias `a` to `alpha`"
        );
        assert_eq!(
            picker.mode(),
            Mode::Search,
            "a successful mutation closes the prompt"
        );
        assert_eq!(store.load().expect("load")[0].aliases, vec!["a".to_owned()]);

        set_term(
            &store,
            &mut picker,
            TermKind::Alias,
            &["alpha".to_owned()],
            "a",
            true,
        );
        assert!(
            picker
                .status()
                .expect("status")
                .text
                .contains("is already set")
        );

        set_term(
            &store,
            &mut picker,
            TermKind::Tag,
            &["alpha".to_owned()],
            "rust",
            true,
        );
        set_term(
            &store,
            &mut picker,
            TermKind::Tag,
            &["alpha".to_owned()],
            "rust",
            false,
        );
        assert!(store.load().expect("load")[0].tags.is_empty());
        assert_eq!(
            picker.status().expect("status").text,
            "removed tag `rust` from `alpha`"
        );

        set_term(
            &store,
            &mut picker,
            TermKind::Alias,
            &["alpha".to_owned()],
            "gone",
            false,
        );
        let status = picker.status().expect("status");
        assert!(status.error);
        assert!(status.text.contains("is not set"), "{}", status.text);
    }

    #[test]
    fn terms_batch_across_multiple_ids_and_report_partial() {
        let (store, _dir) = store_with(vec![
            project("alpha", "/x/alpha"),
            project("beta", "/x/beta"),
        ]);
        let mut picker = picker_with(store.load().unwrap());
        picker.set_mode(Mode::Prompt);

        set_term(
            &store,
            &mut picker,
            TermKind::Tag,
            &["alpha".to_owned(), "beta".to_owned()],
            "rust",
            true,
        );
        let loaded = store.load().unwrap();
        assert_eq!(loaded[0].tags, vec!["rust".to_owned()]);
        assert_eq!(loaded[1].tags, vec!["rust".to_owned()]);
        assert_eq!(
            picker.status().expect("status").text,
            "added tag `rust` to 2 projects"
        );
        assert_eq!(picker.mode(), Mode::Search);

        // Adding a tag that one project already has counts only the one that changed.
        set_term(
            &store,
            &mut picker,
            TermKind::Tag,
            &["alpha".to_owned(), "beta".to_owned()],
            "rust",
            true,
        );
        assert_eq!(
            picker.status().expect("status").text,
            "added tag `rust` to 0 of 2 projects"
        );

        // Removing with a vanished id and one without the term reports partial.
        set_term(
            &store,
            &mut picker,
            TermKind::Tag,
            &["alpha".to_owned(), "vanished".to_owned()],
            "rust",
            false,
        );
        assert!(store.load().unwrap()[0].tags.is_empty());
        let status = picker.status().expect("status");
        assert_eq!(status.text, "removed tag `rust` from 1 of 2 projects");
        assert!(!status.error);

        // Removing when nothing matched flags an error status.
        set_term(
            &store,
            &mut picker,
            TermKind::Tag,
            &["alpha".to_owned(), "vanished".to_owned()],
            "rust",
            false,
        );
        let status = picker.status().expect("status");
        assert_eq!(status.text, "removed tag `rust` from 0 of 2 projects");
        assert!(status.error);
    }

    #[test]
    fn repath_relocates_a_stale_project() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
        let target = dir.path().join("moved");
        std::fs::create_dir_all(&target).expect("create the target directory");
        std::fs::write(target.join("Cargo.toml"), "[package]").expect("marker");
        let discovery = crate::config::Discovery::default();
        let context = Context {
            data_dir: dir.path(),
            discovery: &discovery,
        };
        let (store, _dir) = store_with(vec![project("alpha", "/x/gone")]);
        let mut picker = picker_with(store.load().unwrap());
        health(&store, &context, &mut picker);
        assert_eq!(picker.issues().len(), 1);
        picker.set_mode(Mode::Prompt);

        repath(
            &store,
            &context,
            &mut picker,
            "alpha",
            target.to_str().unwrap(),
            None,
        );
        let saved = store.load().expect("load");
        assert_eq!(
            saved[0].path,
            project::normalize(&target).expect("canonical")
        );
        assert_eq!(saved[0].kind, project::Kind::Rust);
        assert_eq!(
            picker.mode(),
            Mode::Health,
            "repath closes the prompt and returns to Health"
        );
        assert!(
            picker.issues().is_empty(),
            "repathed project disappears from Health view"
        );
        assert!(
            picker
                .status()
                .expect("status")
                .text
                .starts_with("relocated"),
            "{:?}",
            picker.status().map(|status| status.text.clone())
        );
    }

    #[test]
    fn repath_refuses_a_taken_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let discovery = crate::config::Discovery::default();
        let context = Context {
            data_dir: dir.path(),
            discovery: &discovery,
        };
        let taken = dir.path().join("taken");
        std::fs::create_dir_all(&taken).expect("create the target directory");
        let canonical = project::normalize(&taken).expect("canonical");
        let (store, _dir) = store_with(vec![
            project("alpha", "/x/gone"),
            project("beta", canonical.to_str().unwrap()),
        ]);
        let mut picker = picker_with(store.load().unwrap());

        repath(
            &store,
            &context,
            &mut picker,
            "alpha",
            taken.to_str().unwrap(),
            None,
        );
        let status = picker.status().expect("status");
        assert!(status.error);
        assert!(
            status.text.contains("already uses this path"),
            "{}",
            status.text
        );
    }

    #[test]
    fn health_lists_issues_and_spawns_repath_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
        let (store, _dir) = store_with(vec![
            project("alpha", "/x/gone"),
            project("beta", dir.path().to_str().unwrap()),
        ]);
        let mut picker = picker_with(store.load().unwrap());
        let discovery = crate::config::Discovery::default();
        let context = Context {
            data_dir: dir.path(),
            discovery: &discovery,
        };

        health(&store, &context, &mut picker);
        assert_eq!(picker.mode(), Mode::Health);
        let rows = picker.issues();
        assert_eq!(rows.len(), 1, "one stale project: {rows:?}");
        let stale = rows[0].stale.as_ref().expect("stale row");
        assert_eq!(stale.id, "alpha");
    }

    #[test]
    fn add_project_clears_the_prompt_and_shows_the_new_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("alpha");
        std::fs::create_dir_all(&target).expect("create the target directory");
        let (store, _dir) = store_with(Vec::new());
        let mut picker = picker_with(Vec::new());
        picker.enter_add_with(Some(PathBuf::from("/somewhere")));

        add_project(&store, &mut picker, target.to_str().unwrap());
        assert_eq!(picker.mode(), Mode::Search);
        assert_eq!(picker.query(), "alpha");
        assert_eq!(picker.entries().len(), 1);
        let status = picker.status().expect("status");
        assert!(status.text.starts_with("added `alpha`"), "{}", status.text);
        assert!(!status.error);
    }

    #[test]
    fn health_clears_stale_rows_after_a_clean_recheck() {
        let dir = tempfile::tempdir().expect("tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
                .expect("chmod 0700");
        }
        let (store, _dir) = store_with(vec![project("alpha", "/x/gone")]);
        let mut picker = picker_with(store.load().unwrap());
        let discovery = crate::config::Discovery::default();
        let context = Context {
            data_dir: dir.path(),
            discovery: &discovery,
        };

        health(&store, &context, &mut picker);
        assert_eq!(picker.issues().len(), 1, "the stale row is listed");

        // The project is healed in the store; the next check (which reloads
        // first) must drop the old row instead of leaving it armed for `x`.
        let healed = dir.path().to_str().unwrap().to_owned();
        store
            .update(move |projects| {
                projects[0].path = PathBuf::from(healed);
                Ok(())
            })
            .expect("heal the project");
        health(&store, &context, &mut picker);
        assert!(
            picker.issues().is_empty(),
            "a clean re-check must clear the stale rows"
        );
    }

    #[test]
    fn drop_data_dir_compares_canonical_paths() {
        let temp = tempfile::tempdir().expect("tempdir");
        let data = temp.path().join("data");
        std::fs::create_dir_all(&data).expect("create");
        let inside = Dir {
            path: data.join("cache"),
            name: "cache".to_owned(),
            depth: 1,
            project_like: false,
        };
        let outside = Dir {
            path: temp.path().join("code"),
            name: "code".to_owned(),
            depth: 1,
            project_like: false,
        };
        // A `..` spelling still names the data dir.
        let filter = data.join("..").join("data");

        let kept = drop_data_dir(vec![inside, outside], &filter);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].name, "code");
    }

    #[test]
    fn a_failed_add_keeps_the_prompt_open() {
        let (store, _dir) = store_with(Vec::new());
        let mut picker = picker_with(Vec::new());
        picker.enter_add_with(Some(PathBuf::from("/somewhere")));

        add_project(&store, &mut picker, "/definitely/not/a/real/path");
        assert_eq!(picker.mode(), Mode::Prompt);
        let status = picker.status().expect("status");
        assert!(status.error);
        assert!(status.text.contains("does not exist"), "{}", status.text);
    }

    #[test]
    fn add_note_persists_closes_prompt_and_guards_errors() {
        let (store, _dir) = store_with(vec![project("alpha", "/x/alpha")]);
        let mut picker = picker_with(store.load().unwrap());
        picker.set_mode(Mode::Prompt);

        add_note(&store, &mut picker, "alpha", "bad\nnote");
        assert_eq!(picker.mode(), Mode::Prompt);
        assert!(picker.status().expect("status").error);

        add_note(&store, &mut picker, "alpha", "remember me");
        assert_eq!(picker.mode(), Mode::Search);
        let status = picker.status().expect("status");
        assert!(!status.error);
        assert_eq!(status.text, "added note 1 to `alpha`");
        assert_eq!(picker.projects()[0].notes, vec!["remember me"]);
        assert_eq!(store.load().unwrap()[0].notes, vec!["remember me"]);

        add_note(&store, &mut picker, "ghost", "too late");
        let status = picker.status().expect("status");
        assert!(status.error);
        assert!(
            status.text.contains("no longer in the index"),
            "{}",
            status.text
        );
    }
}
