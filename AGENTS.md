# AGENTS.md

`overdosecd` is a small local-first Rust CLI (edition 2024, MSRV 1.100, binary-only
crate). `plan.md` is the forward-looking roadmap (milestones, decided calls,
known limitations); what already shipped is in `CHANGELOG.md`. Read both before
starting roadmap work.

## Commands

CI (`.github/workflows/ci.yml`) runs five ubuntu jobs, all `--locked` and
read-only (`permissions: contents: read`). The crate is Linux-only (a non-Linux
build fails with one documented compile error), and the project runs on a free
Actions plan (2,000 minutes/month), so the budget rule is strict: CI runs on
pull requests only — merging is gated by green PR checks, so pushes to `main`
do not rerun the same work — and only when `src/`, `tests/`, `benches/`,
`build.rs`, `Cargo.toml`, `Cargo.lock`, `rustfmt.toml`, `deny.toml`, or
`ci.yml` itself changed. A docs-only change starts nothing. Batch work locally
and push once; when a push would otherwise start a run it does not need (docs,
metadata), put `[skip ci]` in the commit message.

- `checks` (ubuntu, stable): `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`
- `test` (ubuntu, stable): `cargo test`
- `msrv` (ubuntu, 1.100, matching `rust-version` in `Cargo.toml`):
  `cargo check --all-targets`. The toolchain is passed as `with: toolchain:`
  and a step asserts `rustc --version` against `Cargo.toml`, because Dependabot
  collapses all `dtolnay/rust-toolchain` pins to one ref's SHA — pinning by ref
  name silently becomes "whatever stable is"
- `fish` (ubuntu, stable): builds the binary and smoke-tests the fish wrapper
  and its completion
- `deny` (ubuntu): `cargo deny` over the lockfile — advisories, licenses,
  bans, sources; exceptions live in `deny.toml` with a reason. Third-party
  Actions are pinned to commit SHAs in every workflow (Dependabot keeps them
  current, grouped), runtime values reach `run` scripts through `env`, never
  through a `${{ }}` expression, and `SECURITY.md` documents the threat model

Pushing a `v*` tag runs `.github/workflows/release.yml`: it checks the tag
against `Cargo.toml`, publishes to crates.io (`CARGO_REGISTRY_TOKEN`), and
creates the GitHub release from the CHANGELOG section matching the tag. No
pre-built binaries are produced: `cargo install overdosecd` builds from the
published source.

- `clippy` uses `-D warnings`: any warning fails CI.
- Keep `rustfmt.toml` on stable-rustfmt options only (no `imports_granularity` /
  `group_imports`), or `fmt --check` fails in CI.
- Single tests:

```sh
cargo test matcher::tests::exact_name_beats_prefix                 # unit test (module path)
cargo test --test cli ambiguous_query_lists_candidates_with_exit_1 # integration test
```

## Architecture facts that are easy to get wrong

- Binary-only crate: no lib target, modules declared in `src/main.rs`. Integration
  tests (`tests/cli.rs`) run the built binary through `assert_cmd`; they cannot call
  internal functions. Put testable logic in modules with `#[cfg(test)]` unit tests.
- **stdout contract:** `goto` prints only the path; all human output and errors go
  to stderr. The `ocd` wrapper does `cd "$(overdosecd goto …)"`, so any extra stdout
  breaks the primary use case. Emit command output with `output::print_line` /
  `output::print` (both broken-pipe safe), not `println!`. `--debug` listings go to
  stderr for the same reason.
- Tables measure display width (`unicode-width`), never `chars().count()`, so CJK
  and emoji align. `output::format_projects_with_missing` takes the terminal
  width as an injected `Option<usize>`; `output::terminal_width()` is the only
  tty read and returns `None` when stdout is piped, so piped output is never
  truncated.
- Values that would break the line-oriented output or inject terminal escapes
  are refused at every entry point (`add` path/name/alias/tag, `rename`,
  `alias add`, `tag add`, `note add`, `profile env add`/`profile run set`,
  `doctor --fix` replacement paths) via
  `project::reject_control_chars`: C0 controls (newlines and tab included),
  DEL, C1, bidi overrides/isolates and never-visible characters (zero-width
  space, word joiner, invisible operators, BOM) are all rejected, since a
  cloned repository can bring those characters in its directory names. ZWJ and
  ZWNJ stay legal (emoji and complex scripts need them). The error renders the
  value escaped so the message itself stays one line; the home walk and
  `load_cache` filter such names too, and `doctor` reports pre-guard entries
  (name/alias/tag/note/path **and** stored git remote name/URL) as `unsafe:`.
- Display safety is a property of the **renderer**, not of the stored value:
  entry-point guards cannot see a planted index, a live `.git` read, `$CWD`,
  or an environment variable. `src/sanitize.rs` is the single rule
  (`contains_dangerous`/`is_dangerous`, `text`/`path` for escaping,
  `quoted` for diagnostics); every human-facing sink escapes through it
  (`list`, `info`, `--debug`, `doctor`, picker rows/details/status, the hook's
  hint, every `Error` `Display`), while machine output **refuses** a dangerous
  value instead of escaping it: `goto` and `ui` share `output::print_jump_path`,
  printing nothing and exiting `1` (`Error::RelativePath`, `Error::NonUtf8Path`,
  or `Error::UnsafePath`), and
  `matcher::completion_candidates` drops dangerous names/aliases/tags because
  the shell pastes completion output into the command line. `git::read_remote`
  and `git::current_branch` refuse hostile metadata (the project still
  indexes), so `.git/config` and `.git/HEAD` can never reach a terminal.
  `output::print`/`print_line`/`print_stderr*` are the funnel: they reject any
  escape or BEL that is not one of overdosecd's own SGR colour changes
  (`sanitize::foreign_escape`), so a missed renderer fails closed with
  `Error::UnsafeOutput` (exit `3`) instead of leaking a sequence. `list --json`
  escapes terminal-dangerous characters (except `\n`) as `\uXXXX` so the JSON
  stays valid and passes the output funnel.
- `project::normalize` canonicalizes so stored paths stay `cd`-able.
- Exit codes live in `Error::exit_code()` (`src/error.rs`): 0 ok, 1 user errors
  (no/ambiguous match, missing or stale directory, duplicate, ...), 2 clap usage,
  3 I/O and storage failures (including lock timeouts and config errors).
- Data dir precedence: `--data-dir` > `$OVERDOSECD_DATA_DIR` > platform dir
  (`src/paths.rs`). The flag and the variable must be **absolute**: a relative
  value resolves against the current directory, so a planted folder could
  choose which index is read and written (`OVERDOSECD_DATA_DIR=.` used to create
  the index in the cwd, and the wrapper would `cd` wherever it said).
  `$OVERDOSECD_CONFIG` is absolute-only for the same reason; `config::load`
  refuses a relative one (strict commands exit `1`, `doctor` reports it as a
  config problem, `complete`/`hook`/`init` fall back to defaults as documented).
  Locations come from the hand-rolled `src/dirs.rs` (the unmaintained
  `directories` crate is gone): XDG directories under `$HOME`, with relative
  `XDG_*` values ignored per the spec. An unset `$HOME` errors instead of
  resolving through `getpwuid` (recorded trade-off).
- Store files are not trusted by name: every open refuses a symbolic link
  (`paths::refuse_symlink`) for the SQLite database and its `-wal`/`-shm`/
  `-journal` sidecars, home cache, visit counters, and migration/visit lock
  files (`paths::open_lock_file` uses `O_NOFOLLOW | O_NONBLOCK`, mode `0600`,
  and checks `is_file()`) — a planted `projects.db -> /elsewhere` used to be
  written through, mode included, and a FIFO at `hook-visits.lock` would hang
  every `cd`. Rebuildable files (`home-dirs.json`,
  `hook-visits.json`) treat a link as absent and rescan instead of failing.
  `doctor` reports a link as `symlink:` for every store file (sidecars and lock
  files included), checks `hook-visits.json`/`hook-visits.lock` modes, checks
  owner write bits (`mode & 0o200` + `access(W_OK)`), and survives a
  symlinked database to do it (`load` reports it and `schema_version` tolerates
  it). Paths entering the index must be valid UTF-8
  (`Error::NonUtf8Path`): the old SQLite path used to store a lossy `U+FFFD`
  row it could never load. Quarantine and migration backups share
  `paths::sibling_backup` (a numeric suffix, so two
  events in the same second cannot overwrite the first forensic copy), and
  `paths::write_private` fsyncs the parent directory so the rename itself is
  durable.
- Config file (`src/config.rs`): `~/.config/overdosecd/config.toml`, overridable with
  `$OVERDOSECD_CONFIG` (which must exist). Missing file = built-in defaults, malformed
  file = exit `3`; never a silent fallback. Reads go through
  `paths::open_follow_io` with a 1 MiB cap (`MAX_CONFIG_BYTES`), preserving
  symlinked dotfile configs while refusing FIFOs, directories, oversized files,
  and invalid UTF-8. Settings resolve flag > env > config >
  default. `doctor` is deliberately tolerant: it reports a broken config as an issue
  instead of exiting `3`. `[general]` carries `color`, `hook`, `hint`,
  `hooks` (entry profiles); all three switches default to `false` and
  `init`/the hook/`enter` read them leniently.
  Matcher knobs live in `MatcherConfig` (`src/matcher.rs`)
  and every `rank`/`best` call takes it explicitly.
- The theme (`src/theme.rs`) is a renderer setting installed once in `run`
  after the color mode resolves: `theme::active()` is the one global, like
  `colored`'s override. `ColorSpec` parses named ANSI colors, `color0`–`color255`,
  and `#rrggbb`; `Theme` maps the `Role`s (`accent`, `dim`, `good`, `bad`,
  `warn`, `info`, `border`, optional `text`) to `colored` and ratatui colors.
  CLI output calls `theme::active().paint(Role::…)` (never `.red()`/
  `.yellow()`/`.dimmed()`), and the picker's `Palette` reads the same `Theme`
  (never a literal `ratatui Color`) — that is what keeps a theme unable to emit
  anything but a foreground SGR. `bleed` (rose/bone/ash, the default since
  0.4.0) and `base` (the 0.3.0 look) are built in; `[theme]` overrides roles
  inline; `$OVERDOSECD_THEME` (base|bleed) wins over `[theme] name` and
  overrides still apply. `text` paints the picker canvas only; CLI body text
  stays the terminal's. Hex emits truecolor (colored downscales when
  `COLORTERM` is not truecolor/24bit).
- `projects.json` is *legacy input only* since 0.3.0: `store::json::StoreFile`
  is the `list --json` output shape and `read_legacy` the migration's reader
  (atomic private writes moved to `paths::write_private`). A corrupt file is
  quarantined to `projects.json.corrupt-<ts>`, never wiped; a newer `version`
  is refused; a symlink is refused.
- `projects.db` (SQLite, `src/store/sqlite.rs`) is the only backend: schema v3
  with `meta` (`schema_version`), `projects` (plus `env`/`enter_cmd` profile
  columns since v3; `kind` joined in v1→v2), a `usage` jump log capped at
  `USAGE_KEEP = 500` rows per project (the oldest rows are pruned with each
  jump), and a `notes` table (`project_id`, `seq`, `text`; cascade delete;
  rewritten per project when its list changes). `projects.path` is `UNIQUE`,
  which is the index `profile_for_path` (the `enter` fast path) rides — pinned
  by an EXPLAIN QUERY PLAN test. WAL mode; the file is created mode 0600 and
  WAL/SHM inherit it. `load` never creates the file. `update` runs
  `BEGIN IMMEDIATE` (busy wait ~500 ms, then `Error::LockTimeout`) and *diffs*
  the snapshot so a tracked jump updates one row instead of rewriting the
  index; `save` upserts and only removed ids cascade their `usage`/`notes` rows
  away. `ensure_schema` must stay read-only once the schema exists — running
  DDL on every open would block readers behind another writer. A v1 or v2
  database migrates only on a writable open: `VACUUM INTO` keeps a consistent
  `projects.db.v{1,2}-<stamp>` copy beside it, then the missing `ALTER`s (and
  the notes table, via the idempotent `SCHEMA`) run in one `BEGIN IMMEDIATE`
  transaction that re-reads the version under the lock, so concurrent first
  opens skip instead of failing on the duplicate column. A read-only data
  directory fails reads too: SQLite's WAL needs write access beside the file.
- `[storage] backend` is retired: it still parses (so a 0.2.0 config loads;
  `deny_unknown_fields` would otherwise reject the whole file) and is ignored;
  `doctor` reports it as a stale key. `doctor` and `complete` (plus
  `completions`, `init`, `hook`, `enter`) are dispatched before the strict
  config load and are lenient on env/migration errors, so a broken config or
  bogus env var cannot fail them.
- `doctor` reports the SQLite schema version, checks the database's
  permissions, the data directory's mode (`0700` expected on
  Unix), and indexed values for control characters, flags orphaned
  `projects.db-wal`/`-shm`/`-journal`
  files (only when the database is gone), a `projects.json` that did not
  migrate (`legacy:`), and quarantine files (the `projects.json.corrupt-`
  prefix).
- `migrate` (`src/migrate.rs`) moves `projects.json` into `projects.db` and
  renames the original to `projects.json.migrated-<ts>` (a name that already
  exists gets a numeric suffix, so older backups are never overwritten). It
  serializes concurrent runs with a private flock (`projects.json.migrate.lock`)
  and writes the transient marker via `paths::write_private`. Startup
  runs it automatically before any command touches the index (`migrate::auto`);
  strict commands surface a refusal (`MigrationClash`, exit 1, when the database
  already holds projects; the quarantine error, exit 3, for a corrupt file)
  while `doctor`/`complete`/`hook`/`init`/`enter` warn on stderr and keep
  going. The explicit `migrate` command is the see-it-by-hand path; it is
  idempotent (`AlreadyMigrated` when the database is there and the json is
  gone) and reuses an empty database.
- `overdosecd import zoxide|autojump|zsh-z` (`src/import.rs`) reads each tool's
  own store at its default location or the tool's env override (`_ZO_DATA_DIR`,
  `AUTOJUMP_DATA_DIR`, `$ZSHZ_DATA` — all validated absolute via
  `paths::absolute`), never a shell-out. zoxide's `db.zo` is
  parsed by hand — bincode 1.x legacy (fixint, little-endian) framing: `u32`
  version 3, `u64` count, then per entry `u64 len` + UTF-8 path + `f64` rank +
  `u64` epoch; `bincode` is a dev-dependency oracle for the fixtures, and the
  SQLite magic of pre-0.6 files is recognized only to say so. The store is
  first required to be a regular file (a FIFO or device is refused with a
  clear error instead of hanging or streaming), then read through one handle
  with the 32 MiB cap enforced by the read itself (`take(MAX + 1)`), so a file
  that grows after the check still cannot exceed it; every length prefix is
  bounds-checked, malformed records are counted instead of aborting, relative
  entries are malformed (they would resolve against the cwd), and
  `project::reject_control_chars` runs on every path.
  Imports set counters only (no `usage` rows), dedupe by normalized path
  against the index and within the source, plan against a snapshot, and apply
  in one `Store::update` that re-verifies each path (raced or vanished entries
  are reported, never resurrected). `--dry-run` renders the post-import `list`
  table with the same sort and width rules and writes nothing.
- `clap` definitions are the CLI source of truth. The `ocd` pass-through allowlist
  printed by `overdosecd init` is generated from clap in `src/output.rs`, so new
  subcommands appear automatically — do not hardcode shell allowlists. Hidden
  commands (`complete`, `hook`, `enter`) are filtered out of the allowlist, so
  a project named `complete` stays jumpable while the public `completions` is
  reserved.
- The completion helper (`overdosecd complete <prefix>`, hidden) is dispatched
  before the config load, like `doctor`: it runs on every TAB press and falls
  back to default matcher knobs on a broken config so completion never fails.
  Ordinary prefixes reuse `matcher::completion_candidates` (names + aliases +
  tags, prefix-matched, sorted, stale excluded) with zero extra git I/O. When
  `prefix` contains `:`, `worktree_completion_candidates` resolves the repo
  side confidently via `matcher::best`, collects live `Branch::Named` branches
  from the checkout and existing sibling worktrees (dropping detached,
  vanished, and dangerous names), and emits `{repo}:{branch}`. In bash,
  default `COMP_WORDBREAKS` splits on `:`, so `_ocd` checks
  `COMP_LINE:0:COMP_POINT` and strips `{repo}:` from `COMPREPLY` when readline
  split the token.
- `ocd -` / `overdosecd goto -` is a pre-matcher fast path (checked before the
  worktree colon split and `resolve`): it picks the most recently used indexed
  project other than `project::for_cwd` of `$PWD`, validates
  `output::require_jump_path` before `.exists()` (failing closed on unsafe or
  relative entries), skips vanished intermediates, and records usage unless
  `--no-track`. `ocd`'s bash, zsh, and fish wrappers handle a single `-`
  directly (with optional leading `--no-track`) so errors surface instead of
  falling back to the picker with `--query="-"`. `project::for_cwd` picks the
  longest component-wise prefix match and also backs bare `overdosecd info`.
- The cd hook (`src/hook.rs`, `overdosecd hook`, hidden) is dispatched before the
  strict config load like `doctor`/`complete`. `[general] hook = true` records
  a jump when the current directory is an indexed project
  (via `SqliteStore::id_for_path`, an index lookup instead of loading the whole
  table, then `SqliteStore::record_use`, a real `usage` row); `[general] hint = true`
  counts visits to directories that are not indexed in `hook-visits.json`
  (0600, atomic, rebuildable, never quarantined — 3 visits, 14-day hint
  cooldown, 30-day decay, and a 500-entry cap, all fixed constants). The hook
  is silent on success, may print one stderr line, and never exits non-zero: it
  must not be able to break a `cd`. `overdosecd init` installs the wrapper
  whenever either knob is on, and all three wrappers jump with `builtin cd` so
  the hook can never double-record a `ocd` jump.
- Entry profiles (`src/enter.rs`, `overdosecd enter`, hidden) are the
  wrapper's post-`cd` step, dispatched before the strict config load and
  gated by `[general] hooks` (default off, read leniently): the *generated
  wrapper* only carries the `enter` call when the switch was on at `init`
  time, so a default install pays no extra process per jump. `enter` resolves
  the just-entered path with `SqliteStore::profile_for_path` (the UNIQUE-index
  lookup), then prints quoted shell code — bash/zsh `export` plus a grouped
  `{\n{cmd}\n} || printf` warning, fish `set -gx` plus newline-separated `or` —
  that the wrapper `eval`s/`source`s (passing `-- "$target"`). Every jump
  branch in `ocd` uses `builtin cd --` and ends with `return 0`, and leading
  `--no-track` is forwarded to `goto`/`ui`.
  It must never break a jump: every failure is a stderr warning with empty
  stdout and exit 0. A planted index cannot smuggle anything in: variable
  names must be shell identifiers, values and the command pass
  `reject_control_chars` when written and again when rendered, and an
  unrenderable profile is *refused*, never escaped. The command is shown on
  stderr before it runs; a failing command warns instead of propagating.
  Imports and scans never write a profile.
- Worktrees are live, not indexed: `git::worktrees_in` reads
  `<common-dir>/worktrees/*/gitdir` (first line only, `read_small` caps,
  symlinked admin dirs skipped, registrations whose checkout vanished
  skipped, the calling worktree itself skipped, at most `MAX_WORKTREES = 64`),
  and the worktree's branch comes from its own admin `HEAD`. `info` lists
  siblings after the remote. `ocd <name>:<branch>`
  is a deliberately separate pre-matcher lookup: split at the last colon, resolve
  the project with the normal matcher (honoring `--confident`), then match
  `Branch::Named` exactly — the current checkout first, then siblings. The
  colon form must never reach `rank`/`best`; scores and tie-breaks stay
  bit-identical. A worktree target is not an index row, so `goto` prints it
  with the usual safety check but records no usage.
- The picker (`overdosecd ui`, `src/ui/`) draws on the controlling terminal
  (`/dev/tty`) and writes *only* the chosen path to
  stdout, so `cd "$(overdosecd ui)"` works even though stdout is a pipe —
  `open_terminal()` must never touch stdout. No terminal = `Error::NoTerminal`
  (exit 1), cancel = exit 1 with empty stdout. `src/ui/picker.rs` is the
  terminal-free state machine (`handle_key` → `Outcome`), `src/ui.rs` executes
  outcomes against the store, `src/ui/render.rs` only draws; keep interaction
  rules in the state machine so they stay unit-testable (CI has no pty).
- The picker draws *inline* (`Viewport::Inline`), anchored where the cursor
  was: no alternate screen, scrollback untouched, and exiting erases from the
  box origin downwards and parks the cursor there, so the shell's next prompt
  lands where the box was. Do not use `Terminal::clear()` for that: in ratatui
  0.30 it snapshots the cursor position, erases the viewport, then restores
  the snapshot — a box-height of blank lines between the `ocd` line and the
  next prompt — and it gates the erase behind a blocking cursor query, so a
  terminal that does not answer `ESC [ 6 n` kept the whole box on screen.
  `Session::drop` calls `Backend::set_cursor_position` +
  `Backend::clear_region(AfterCursor)` instead.
  `viewport_height` clamps `[ui] height` so the box never hides the whole
  terminal; the layout is list / input / hints, and `[ui] border = true` adds
  a frame. A terminal narrower than before the session makes ratatui clear the
  *visible screen* once (never the scrollback) to avoid wrapping the redraw;
  wider or same-width resizes redraw cleanly.
- The picker routes `SIGTERM`/`SIGINT` (`SIGHUP` on Unix too) through a
  `signal_hook` flag checked each loop (the poll timeout is 200 ms so a signal
  is noticed promptly) and exits via the cancel path. That is not politeness:
  a default signal disposition would skip every `Drop`, and the shell would
  keep a mouse-reporting terminal. The handlers are registered *before*
  `Session::enter` enables raw mode/mouse/paste, so a signal during startup
  takes the cancel path too. Every exit path must run `Session::drop`'s
  restore (erase, raw mode off, bracketed paste off, mouse off, cursor show).
- `src/ui/backend.rs` exists for one reason: crossterm's cursor query writes
  `ESC [ 6 n` to *stdout*, which the wrapper captures with `$(...)`.
  `TtyBackend::get_cursor_position` sends the query on a non-blocking
  read+write `/dev/tty` handle instead: a 1 s deadline loop, a lenient parser
  (typed input in front of the report is tolerated), and a bottom-edge
  fallback. A terminal that never answers must keep the box usable, never end
  the session, and no reader thread may outlive the query (it would steal
  typed input). Never let
  ratatui's inline viewport reach crossterm's own position query — that bug was
  caught by the pty harness reading stdout.
- Mouse: `[ui] mouse = auto` captures in a plain terminal but leaves the mouse
  to tmux/zellij/screen (`in_multiplexer`: `TMUX`, `ZELLIJ`, `STY`), because
  capturing it suspends the multiplexer's own pane UI while the
  picker runs. Capture must be released on every exit path (`Session` and
  `PendingRestore` drops). The wheel moves three rows; clicks map back through
  the list geometry the renderer records (`set_list_geometry`).
- The picker's input modes are `Search` (typing filters; j/k are characters),
  `Nav` (Tab; j/k move) and `Prompt` (the one-line inputs behind `Ctrl+a` and
  the palette's rename/alias/tag/note/repath actions). `Ctrl+p` pins, `Ctrl+a`
  adds; both go through `Store::update` with a re-verify by id, and add reuses
  `project::insert` (the `cmd_add` path) after expanding `~` and normalizing.
  `matcher::highlight_indices` is display-only and must never feed
  `score`/`rank`, so highlighting cannot change ordering. Pasted text drops
  control characters: multiplexers wrap paste in bracketed-paste envelopes,
  and a pane-run harness proved those can carry escape bytes into a query
  otherwise.
- The picker's views are `Mode::{Search, Nav, Prompt, Palette, Help, Health}`;
  `handle_key` returns `Outcome::{Continue, Cancel, Run(RunAction)}` and
  `ui.rs` is the only place that touches the store. `src/ui/actions.rs` owns
  the palette catalog (`Action`), the prompt labels (`PromptKind`), the fuzzy
  `palette_matches`, and the `?` help lines. Prompts prefill per kind (rename
  with the current name, repath with the stale path); `Confirm` guards removals
  and rename collisions with `y/N`. Marks (`m`) turn pin/remove/alias/tag into
  batches: one `Store::update`, re-verify each id, skip vanished ones and
  report "applied N of M" exactly like `doctor --fix`.
- The health view is `doctor::inspect` (rows built in `ui.rs`) plus
  `doctor::validate_target` and `doctor::apply_repairs` for relocation, and
  removal for `x`. The detail pane takes rows *from the list* rather than
  growing the box: the inline viewport height is fixed at session start and
  must not resize mid-session. Sort uses `project::sort_key`, the same
  comparator as `list --sort`, so the two cannot drift. `ui --query <TEXT>`
  prefills the search box (the wrapper's no-confident-match fallback uses it).
- The pty smoke harness emulates the screen (cursor moves, `J`/`K` clears,
  SGR ignored) and **answers the cursor-position query with the emulated
  cursor's real position**. A hardcoded answer places the inline box wrongly
  and its exit-clear then wipes real output — that is what the `KEEP-ME-42`
  screen check guards. One scenario instead leaves the query unanswered
  (`answer_queries=False`): the picker must open on its fallback anchor, jump,
  and still restore the terminal. Every exit check also asserts bracketed
  paste was released and the cursor shown again.
- Empty-query ordering is `project::sort_key` (pinned, then last used,
  then name — the same key backs `list`'s default sort) through
  `sort_by_cached_key`; non-empty queries go through `matcher::rank` (the
  picker uses `rank_indices`, which skips materializing `Match` names/paths,
  and `signal_score` compares a per-candidate `Lowered` view built once per
  query; one shared `SkimMatcherV2` serves every path). A keystroke re-ranks
  100k projects in ~38 ms (37.6 ms one word, 45.9 ms two words as of 0.3.0;
  `ui::picker::tests::rank_latency_at_100k`, `#[ignore]`d, run with
  `--release -- --ignored --nocapture`). If that ever needs fixing, narrowing
  to the previous query's candidate set is provably equivalent when the new
  query extends the old one (every signal is subsequence-based).
- The picker's event loop only redraws when something changed (details/home
  updates report it; events mark it dirty), so idle poll timeouts repaint
  nothing.
- Bare `ocd` opens the picker: the shell wrappers in `src/output.rs` run
  `overdosecd ui` and `cd` to what it prints; `ocd ui` and `ocd --ui` are the
  same, and the usage text is gone. `ui` joins the subcommand names reserved
  by the wrapper.
- Subcommand names are reserved by the `ocd` wrapper, so a project literally named
  `tag` (or `ui`, `note`, `profile`) must be jumped to via `ocd goto tag`.
- Git metadata: the remote is stored in `Project.git` at add time (`add --force`
  refreshes it live, as does `doctor --refresh`), while `info` reads the branch
  live. Every `.git` read is capped
  (`HEAD`/`gitdir:`/`commondir` 64 KiB, `config` 16 MiB) and only the first
  line of a `gitdir:`/`commondir` indirection is used, so a hostile repository
  cannot feed an unbounded read into `add`, `import`, or `doctor --refresh`. A
  remote's name and URL are length-capped (4 KiB / 8 KiB) before they enter
  the index, because every `list`/`goto` re-reads them; quoted section names
  unescape git's `\\`/`\"` (a dangling escape is absent, like every other
  parse failure). The
  read stats before opening, so a planted FIFO can never block it. Config reads
  follow `include.path`/`includeIf` (`gitdir:` and `gitdir/i:`) under fixed
  budgets (≤8 files, 16 MiB merged, regular files only, cycles cut) and apply
  `url.<base>.insteadOf` by longest prefix; the `gitdir:` wildmatch subset is
  `*`/`**`/`?` (no character classes, no `onbranch:`), every failure means
  "absent", and the merged text is re-parsed once. Bare repositories are
  detected through `core.bare` or the `HEAD` + `objects/` + `refs/` layout.
  `project.git.is_some()` is the
  repository signal for ranking — do not reintroduce a per-query stat. `git.rs` is
  a hand-rolled reader (`.git` file indirection + `commondir`); no `git2`, no
  subprocess.
- `Project.kind` (`rust | node | python | go | unknown`) is detected once from
  marker files at `add`/`--force` and by `doctor --refresh`, stored (the SQLite
  `kind` column; JSON carries it with a serde default), and never stat'd on the
  query path. It is display and filter only (`info`'s `type:`, `list --type`,
  the picker badge) — never a matcher signal.
- Index writes go through `SqliteStore::update(|projects| …)`, which owns
  lock → load → mutate → save: one `BEGIN IMMEDIATE` transaction with a
  ~500 ms busy timeout. Route mutations through `update`; `save` (the
  whole-snapshot path the migration and tests use) is a separate inherent
  method so an ordinary caller cannot bypass the diff-and-lock path. Readers
  do not lock.
- Matcher fuzzy signals are hard-capped (base + clamp: name ≤ 700, alias ≤ 400,
  path ≤ 200, repo ≤ 300) and `signal_score()` skips one once the running best
  exceeds its total cap: `improve` only replaces on a strict win and the signal
  order is unchanged, so scores and tie-break reasons stay identical (Phase 10e,
  output-identical optimization). Do not reorder the signals — `--debug`
  output and tie-breaks depend on the order.
- `matcher::rank` splits the query on whitespace. One term takes the original
  path exactly; several terms require every term to match (AND), sum the
  per-term signals, and apply the bonuses once — and the *whole* query still
  scores as one term, so names containing spaces match exactly (a tie goes to
  the whole query). The fuzzy path signal scores only `Component::Normal`
  names, so the root `/` cannot make a query match every absolute path.
  `Match.terms` carries the per-term hits, `all_confident()`
  is the rule behind `goto --confident`/`ocd`, and `--debug` prints per-term
  lines only when more than one term contributed. Single-word scores, reasons,
  and ordering are bit-identical; `highlight_indices` unions every term
  (display-only, never fed back into scoring).
- `list` stats each project exactly once per run: `cmd_list` computes
  `missing: Vec<bool>`, hides by it, and hands it to
  `output::format_projects_with_missing`, which also derives the `!` footer. The
  plain `format_projects` wrapper is `#[cfg(test)]` and re-stats; production
  code must not call it.
- `SqliteStore::record_use` records a jump in one `BEGIN IMMEDIATE`
  transaction (`MIN(use_count + 1, …)`) that also appends to `usage` and
  prunes that project's log; `recent_uses` returns newest-first timestamps.
  Timestamps are stored with `SecondsFormat::Micros` (fixed width), so the
  `ORDER BY used_at` string sort stays chronological inside one second.
  `goto` prints the path before recording usage, so a failed bookkeeping write
  only produces a stderr warning; keep it that way.
- `list --since <WHEN>` (`src/time.rs`) accepts durations (`30m`, `48h`, `7d`,
  `2w`, `1y`) and dates/RFC 3339 (`2026-09-01`); `now` is injected, invalid
  values exit 1 via `Error::InvalidValue`. It filters on the cached
  `last_used_at` before sorting, so never-used
  projects are excluded, and its empty result prints its own message
  ("no projects jumped to since …") instead of the empty-index one.
- `info` appends a `history:` line (up to 5 most recent jumps, relative times)
  only when `recent_uses` is non-empty, and numbers a project's notes under
  `notes:` (display-only, like `kind` — never a matcher signal).

- The home fallback (`src/discovery.rs`) never indexes anything: it walks
  `$HOME` within a depth cap (`1..=max_depth`; `--max-depth 0` is rejected by
  clap) and an entry budget applied *during* the walk
  (`max_entries * 8`, enforced both between directories and inside one wide
  directory, so a planted tree cannot grow the queue before the final
  truncate), without following symlinks, skipping `DEFAULT_SKIP` plus
  `[discovery] skip`, and scores the cached directories (name fuzzy,
  project-like bonus, depth penalty). The walk canonicalizes its root, never
  offers the root itself, and drops non-UTF-8 names (the cache is JSON; one
  such name used to fail the whole write). A skip pattern containing `/`
  matches
  trailing path components, so `.local/share/Trash` actually skips; a bare
  pattern matches the directory name. `home-dirs.json` and `hook-visits.json`
  are read only when they are small regular files, so a planted giant file is
  ignored instead of parsed. Home rows appear only when
  the index has no match (or the palette's "also search home" forces them),
  carry no id, so `targets()` stays empty and `Enter` jumps without recording
  usage; `Ctrl+a` prefills the add prompt with the row's path. The event loop
  owns everything blocked: it loads `home-dirs.json` lazily via
  `picker.needs_home()`, scans on a thread when the cache is missing or older
  than `ttl_hours`, picks the result up on a 150 ms `event::poll` (blocking
  otherwise), and filters out the data dir before handing dirs to the picker.
- `home-dirs.json` is written by `paths::write_private` (atomic, `0600`)
  and is *rebuildable*: a broken or older-version cache is ignored, never
  quarantined like the index. `overdosecd scan --home [--refresh] [--dry-run]`
  is the explicit control; `doctor` prints a `home cache:` line and reports a
  cache mode wider than `0600` (`Issue::CachePermissions`). `scan <root>...`
  previews explicit roots through the same walk and options (`discovery::
  best_first` orders them project-like first), writes neither the cache nor
  the index, and the mode is exclusive with `--home` via a clap arg group
  (`--refresh`/`--dry-run` are cache-only and conflict with roots). Measured
  on a real home (3,361 dirs, 344 project-like): warm scan ~56 ms, cold first
  scan ~12 s (I/O-bound), cache ~550 KB, parse ~a few ms.
- The empty-index behavior depends on the fallback: with `[discovery] home =
  true` (the default) `overdosecd ui` opens the picker with "type to search your
  home directory", and only `home = false` restores the `EmptyIndex` error.
- `ocd <query>` is jump-if-confident: `goto --confident` refuses matches that
  are only fuzzy (`Reason::is_confident`, a predicate over the documented
  classes — never a score) with `Error::WeakMatch` (exit 1, one line), and the
  wrapper answers *any* goto failure by opening `ui --query "$*"`, so
  ambiguous, missing, stale, and weak queries all become a picker. Its no-tty
  branch keeps plain `goto` with today's messages: scripts depend on that.
  `ocd --cmd …` runs the CLI only (subcommands pass through, anything else is
  `goto`) and never opens a picker or changes directory. Completions offer
  `--cmd` and the subcommands after it.

## Index mutations

`pin`/`unpin`, `rename`, and `alias`/`tag add|remove` follow one pattern: resolve
the target with `matcher::best` *outside* the lock, then re-verify by `id` inside
`Store::update` and fail with `NoLongerIndexed` if it vanished. Keep new
mutations on that path. `rename` refuses a case-insensitively taken name unless
`--force`; idempotent operations succeed with an "already …" note.
`project::insert` takes the detected `(GitInfo, Kind)` from its caller; `add`,
`import`, and `doctor --refresh` detect *before* the transaction, because
`.git` reads under `BEGIN IMMEDIATE` block every other terminal's writes.
Picker `add` and `repath` detect before `update` as well
(`doctor::prepare_repairs`).

`doctor --fix` is the deliberate batch exception: it collects repairs
interactively outside the lock, then applies them in one `update` that
re-verifies each `id` and *skips* vanished or newly-colliding targets instead of
failing the whole session. `doctor` alone is read-only and exits `1` when it
finds issues; `doctor --refresh` detects git metadata outside the lock and
applies it inside, re-verifying `id` + `path`.

## Testing conventions

- Integration tests: use the `Sandbox` helper in `tests/cli.rs` (canonicalized
  temp `HOME` + `OVERDOSECD_DATA_DIR` + isolated `XDG_CONFIG_HOME`, `NO_COLOR=1`).
  The canonical root matters: stored paths are canonical, so a raw tempdir
  path (when `/tmp` is symlinked, for example) breaks `~` assertions. Config
  tests point
  `OVERDOSECD_CONFIG` at a file inside the sandbox so they do not depend on
  platform paths.
- `Sandbox::new()` is the single backend now (SQLite): it writes no config
  unless a test calls `write_config`, and then `std_cmd` points
  `OVERDOSECD_CONFIG` at that file. `age_last_used` edits the database
  directly; `write_json_index` seeds a legacy `projects.json` for the
  migration tests.
- Edition 2024 makes `std::env::set_var` unsafe: never mutate env vars in tests.
  Use injected parameters instead (`expand_tilde_with`, `shorten_home(path, home)`,
  `relative_time(when, now)`, `format_projects(projects, home, width)`).
- Color assertions need `colored::control::set_override(false)` in-process because
  `colored` follows the tty.
- Permission tests are `#[cfg(unix)]`, restore their modes before the tempdir
  drops, and skip via `permissions_are_ignored` when running as root, where
  permission bits are not enforced.
- Lock and concurrency tests open a second `rusqlite` connection and hold
  `BEGIN IMMEDIATE`. The stress test spawns the built binary via
  `env!("CARGO_BIN_EXE_overdosecd")`; `assert_cmd`'s `spawn` is private. Bench
  targets get the same variable, which is how `benches/cli.rs` finds the binary.
- Benchmarks: `cargo bench` runs `benches/cli.rs` (criterion, `harness = false`)
  over 1k/10k/100k fixtures, each iteration spawning the real binary, plus
  `import autojump-1k` (a fresh index per iteration, since imports are
  idempotent). CI does not run them; record numbers in the active milestone
  and `CHANGELOG.md` when they change. Fixtures hand-write `projects.json`
  and the database is built from it with one `migrate` run — never loop `add`.
- `proptest` (dev-only) guards the matcher — `rank` never panics on arbitrary
  queries and names, ranking is deterministic, a single contributing term
  keeps the old confidence rule — and the import parsers: arbitrary bytes are
  counted into exactly one bucket, and the bincode parser either rejects the
  frame or stays inside the buffer. Keep the properties cheap; they run on
  every `cargo test`.
- Fish is not installed on this machine; the fish wrapper and its completion
  are smoke-tested by the `fish` CI job and cannot be verified manually. Bash
  and zsh are available for manual shell tests.
- Completion smoke tests without a pty: for bash, call `_ocd` directly with
  `COMP_WORDS`/`COMP_CWORD` set and inspect `COMPREPLY`; for zsh, source the init
  script after `compinit -u` and assert `${_comps[ocd]}` is `_ocd`. Registering
  must stay eval-clean (no output at setup time) in every shell.
- Manual shell test: the wrapper calls `overdosecd` by name, so put the binary on
  `PATH` (e.g. `target/debug`) before `eval "$(overdosecd init zsh)"`.
- The picker's end-to-end behavior (jump, filter, Tab+j/k, pin, add, cancel,
  SIGTERM mid-session, mid-session resize, a terminal that never answers the
  cursor query, both wrappers, the entry profile
  applied through the bash wrapper) is
  checked by `scripts/picker-smoke.py`, which drives the real binary through a
  pty and reads the path from a redirected stdout:

```sh
cargo build && python3 scripts/picker-smoke.py   # --release / --binary PATH also work
```

  It answers the inline
  viewport's cursor query itself — *every* time it is asked, including the
  re-anchor after a resize; answering only the first query made a resize kill
  the picker with an I/O error, which is how that rule was learned. One
  scenario deliberately leaves the query unanswered and expects the fallback
  anchor to survive. It drives
  real mouse sequences and asserts the escape stream carries no alternate
  screen, no scrollback clear, and no visible-screen clear except the one
  ratatui emits on a horizontal shrink. It also asserts that every exit path
  parks the emulated cursor at the box origin with no exit-time cursor query —
  the check that would have caught the ratatui 0.30 `clear()` gap — and that
  bracketed paste is released and the cursor shown. It runs headless through
  `pty.fork` (python3 + bash + zsh), not part of CI; add a scenario there when
  picker interaction changes. It runs `target/debug/overdosecd`, so
  `cargo build` first: `cargo test` builds a different binary and leaves the
  harness target untouched. Exercising the picker inside a tmux pane/split
  stays a manual check.
- Dependency note: the MSRV tracks current Rust stable (`rust-version` in
  `Cargo.toml`, currently 1.100), and moved there with the ratatui 0.30 stable
  upgrade — 0.30.2 pulls `ratatui-core 0.1.2` (`lru ^0.18`) and
  `ratatui-widgets 0.3.2` (`time ^0.3.47`), which retired the beta pin and
  both inherited advisories at once. Run `rustup update` before raising
  `rust-version`; local builds fail against a newer declaration. `rusqlite` is
  0.42 (bundled SQLite 3.54.1); 0.41's iterator-returning column APIs and
  PRAGMA-name check do not touch the store, which only uses
  `prepare`/`query_map`/`query_row`/`execute_batch` and `PRAGMA journal_mode`.
  `bincode` is
  exact-pinned (`=1.3.3`) and must stay there: the crate is unmaintained and
  its 3.0.0 release is a lone `compile_error!` published to announce that, so
  it compiles nowhere (and no fixed 3.x is coming); 1.3.3 is the dev-only
  fixture oracle for the zoxide parser, not a runtime dependency.

## Git flow

Work on a feature branch and open a PR; `main` is expected to stay CI-green. CI
runs on pull requests only (see the quota rule under Commands), so a merge
starts no second run. Merging is the maintainer's call.

## Docs

- `README.md` — user-facing behavior, install, shell setup, exit codes.
- `plan.md` — the forward-looking roadmap: milestones with task lists and
  definitions of done, a `Decided` record, known limitations (each tagged with
  the milestone that fixes it), recorded performance numbers, and the release
  process. Tick checkboxes when a milestone ships and move the shipped work
  into `CHANGELOG.md`.
- `CHANGELOG.md` — what shipped, per release; the source for GitHub release notes.
- `scripts/picker-smoke.py` — manual pty end-to-end check for the picker.
