# Changelog

All notable changes to this project are documented in this file. The format is
based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.5] - 2026-12-31

Full-repository audit and hardening pass plus new jump and picker conveniences.

The audit closed shell-completion injection, relative-path escapes, database and sidecar hangs, hostile git config blowups, entry-command quoting, export data loss, migration recovery, schema races, clock skew, and picker terminal cleanup. New in this release: `ocd -`, `ocd goto` jumping, worktree branch completion, `list --tag`/`--pinned`, bare `info`, and picker notes.

### Added

- `ocd -` / `overdosecd goto -` jumps to the most recently used project other
  than the current one, skipping vanished directories and honoring
  `--no-track`; `ocd --cmd -` stays CLI-only.
- `ocd goto <name>` now changes directory like a normal jump, so projects whose
  names collide with subcommands work directly; `ocd --cmd goto <name>` and
  `overdosecd goto <name>` remain print-only for scripts.
- Live `<project>:<branch>` worktree completion after a colon, covering its
  current checkout and sibling worktrees (skipping detached, vanished, and
  unsafe names). Bash handles its colon word-breaking split.
- `list --tag TAG` (repeatable, all must match) and `list --pinned` filters
  with dedicated empty-list messages.
- Bare `overdosecd info` defaults to the most specific indexed project
  containing the current directory.
- Action palette "add a note" so single-line notes can be added without leaving
  the picker.
- `list --json` now exports the full store, including notes and entry profiles.

### Security

- Bash completion shell-quotes every candidate, so spaces and shell
  metacharacters in project names or git branch names cannot execute when
  pasted. Zsh and fish completion gained the missing first-word flags
  (`--ui`, `--help`, `--version`), safer quoting, and no duplicate flags.
- The database and its WAL/SHM/journal sidecars refuse FIFOs, sockets, devices,
  and directories as well as symlinks, and SQLite opens with a no-follow flag
  after canonicalizing the parent directory. A planted FIFO no longer hangs
  every command and shell prompt.
- Hostile `.git/config` files are bounded: `url.<base>.insteadOf` bases are
  validated once and capped per file (4096 rules), `includeIf` conditions are
  evaluated once per section, and over-long or empty `gitdir:` patterns are
  rejected before matching.
- `enter` commands are shell-quoted and evaluated in isolation, and the `cd`
  hook can never fail the `cd` (even under `set -e`). A bad data directory or
  unset home only warns for the hook and `enter`.
- Stored paths are checked for absoluteness before any filesystem or git read
  in worktree lookup, `info`, `list`, `doctor --refresh`, import dry-run, and
  the picker, so a planted relative row cannot probe the current directory.
- `doctor` now checks sidecar and migration-lock permissions, treats a
  directory replaced by a regular file as stale, and reports a broken config
  symlink instead of silently falling back to defaults.
- XDG directory variables work without a home directory; `~//` and `.//`
  include patterns no longer resolve to filesystem root; invalid trailing
  slashes, `[include "sub"]` subsections, and empty `gitdir:` conditions no
  longer misbehave.
- Relative override paths remain refused, symlinks on store files remain
  refused, and config reads stay capped and non-blocking.
- Updated `serde_json` to 1.0.158 for the JSON map-key advisory (RUSTSEC-2026-0659).

### Fixed

- `enter` no longer breaks on comments, trailing backslashes, or syntax errors,
  and a command error never drops the exports above it.
- Stale migration markers are cleaned up, manual `migrate` reports an
  interrupted migration instead of "already migrated", duplicate project ids
  are rejected with the JSON index restored, backup files never collide or
  delete each other, and a concurrent schema upgrade never silently touches a
  newer schema.
- Future timestamps are clamped in the home cache and imports; duplicate
  import paths (for example a symlink and its real directory) merge keeping
  the highest score and newest timestamp; dry-run names are trimmed like real
  imports.
- Picker fixes: no blank branch row hiding notes or history, pasted text
  ignored behind a confirmation, scrollable help, a fitting and scrolling input
  line, visible confirmations in tiny frames, Health and Migrate and partial
  pin actions reload the index, repath distinguishes a taken path from a
  removed project, modified `y`/`n` keys no longer confirm, and the
  search-home action respects `[discovery] home = false`.
- `profile env remove` can delete an invalid key that `doctor` flagged;
  `import --min-score` accepts negative values.
- Parser polish: legacy index version 0 is rejected, sockets and raced symlinks
  are quarantined or mapped correctly, a second `core.bare` value wins, and
  name-collision checks use the same Unicode case fold as `doctor`.
- Repeated reads show one consistent snapshot, profiles without environment
  variables are stored without a JSON blob, and new note-less projects skip a
  needless note write.
- Benchmarks reset state per iteration; tests and the pty smoke harness scrub
  host environment overrides, drain terminal output reliably, honor the signal
  timing, track resized screens, clean up temporary directories, and cover zsh
  dash/goto/completion behavior.

### Performance

- The `cd` hook looks up its project through the path index instead of loading
  the whole index on every `cd`.
- `import --dry-run` skips git and project-kind detection.
- `list --json` is the only list mode that loads notes and profiles; plain
  `list` stays lean.

### Documentation

- README, SECURITY, plan, and AGENTS corrected and tightened: matching order,
  `list --since` semantics, `ocd goto` behavior, stored-metadata doctor hint,
  and the new hardening rules.

## [0.4.4] - 2026-11-15

Full-repository review fixes (OCR session `3c611478`): 154 findings triaged,
every confirmed defect fixed in one branch.

### Fixed

- A failed migration is retryable: the legacy `projects.json` moves aside
  before the database is written and is restored if the write fails, instead
  of leaving "populated database + live JSON" behind (a permanent
  `MigrationClash` for every later command).
- The cd hook can no longer be poisoned by one non-UTF-8 directory: such a
  visit is skipped, the counters keep persisting, future timestamps are
  clamped on load, and the read-modify-write is serialized with `flock` so two
  shells' jumps cannot lose an update.
- Configuration: `[matching]` weights and `discovery.max_entries` have upper
  bounds (an absurd value used to overflow a debug build and silently invert
  the ranking in release), and scoring saturates as defense in depth;
  `--min-score` refuses `NaN`/`inf`; `color+12` is no longer a valid color.
- The output funnel now fails closed for every dangerous class: leaked `CR`,
  `TAB`, newlines on line-oriented sinks, DEL, C1 controls, bidi marks
  (`U+061C` included) and invisible characters are refused, and only the SGR
  parameters `colored`/the theme emit pass (blink, conceal, reverse,
  underline and strike are foreign).
- The picker no longer stats every visible row per frame (the missing cache is
  filled on every refilter), honours hide-missing for typed queries too, keeps
  marks when a home row is highlighted, clamps the highlight when home results
  are cleared, and every detail-pane line clips to the pane's fixed height.
- The cursor-position query drains stale reports before asking, parses the
  last complete report, and surfaces real I/O errors instead of anchoring as
  if the terminal had simply not answered.
- `doctor --fix` escapes the relocation target it echoes; health rows sanitize
  their labels; `goto`/`ui`/`print_path` refuse a non-UTF-8 path instead of
  printing a lossy one.
- `add --force` can no longer steal another project's name and keeps the
  stored remote when detection yields `None`; `project::insert` normalizes
  name/aliases/tags for every caller; `~` expansion no longer round-trips
  through `to_string_lossy`.
- `.git` reads open with `O_NOFOLLOW|O_NONBLOCK` and check the handle (a
  swapped-in FIFO can no longer block), `HEAD` contributes only its first
  line, branch names are capped, `[core "x"]` no longer counts as
  `core.bare`, the worktree listing is bounded, and include reads are capped
  by the remaining byte budget.
- Import: a directory with no derivable name is counted as `unnameable` while
  planning, git/kind detection runs only for entries that survive `--limit`,
  and the under-lock re-verify uses a set instead of a full scan.
- The picker's cursor query no longer desyncs the terminal, and the worktree
  `name:branch` fast path checks that the checkout still exists.
- Shell completion dies only on a real stat for projects with a matching
  candidate; the `owner/repo` slug comparison no longer allocates per term.
- `cargo package` no longer ships the test suite, scripts, and CI files;
  release re-runs from the same tag skip an already-uploaded version and an
  existing GitHub release; the MSRV check parses `Cargo.toml` with
  `tomllib` and fails loudly when the field is missing.

### Changed

- The direct `signal-hook` dependency is replaced by `signal-hook-registry`
  (both 0.3/0.4 majors in the graph share it), and `libc` is a single unix
  runtime dependency for `flock(2)`.
- `completions` now runs before the strict config load, like `init`.
- Palette `j`/`k` stay navigation on purpose (documented as `shortcut:`), so
  the palette query cannot contain those two letters.
- `list --json` keeps pretty-printing through the raw output sink.

### Performance

- `SqliteStore::update` diffs against per-row fingerprints instead of
  deep-cloning the whole index; the migration checks emptiness with one
  `EXISTS` query; `doctor --refresh` applies metadata with a hash lookup per
  project; the picker's mark/selection paths use sets.

## [0.4.3] - 2026-11-15

Bound the remote URL after `insteadOf` rewriting.

### Fixed

- `.git` parsing: a remote URL rewritten by `url.<base>.insteadOf` is
  length-checked again after the rewrite, so a hostile config can no longer
  inflate the stored URL past the 8 KiB cap that was enforced only at parse
  time.

## [0.4.2] - 2026-11-13

Correctness, safety, and terminal fixes from a full repository audit.

### Fixed

- `goto /` and the picker's `/` search no longer match every project: the
  filesystem root is not a searchable path component.
- The picker's health view clears repaired rows, so `x`+`y` can no longer
  remove a project that was just relocated.
- The picker survives terminals that never answer the cursor-position query
  (slow SSH links, emulated terminals): the box anchors at the bottom edge
  instead of the session ending, a reply is still parsed when typing preceded
  it, and signal handlers are registered before the terminal is captured.
- A terminal too small for the bordered box drops the border instead of
  hiding an armed `y`/`N` confirmation.
- Home discovery never offers its own root, skips non-UTF-8 directory names
  (which could make the cache unwritable), respects its entry budget inside a
  single huge directory, and dedupes canonical paths.
- `.git` parsing: the worktree cap keeps a deterministic subset, remote
  names/URLs are length-capped before they enter the index, and quoted
  subsection names unescape git's `\\`/`\"`.
- Jump history stays chronological for jumps within one second; the
  pre-migration database copy retries a same-second name race and is kept
  `0600`.
- Index mutations no longer hold the write lock across `.git` reads (`add`,
  `import`, `doctor --refresh`), so a second terminal does not time out.
- Diagnostics: weak-match refusals name the weak term, `enter` escapes the
  path in its refusal warning, fish completion ignores dash tokens, and
  `--debug` prints one listing for a `name:branch` miss.

### Changed

- Successful rename/alias/tag prompts close instead of staying editable, so a
  second Enter cannot re-submit the same mutation.
- The pty smoke harness gained a silent-terminal scenario and asserts
  bracketed-paste/cursor restoration on exit; `TestBackend` tests now cover
  the picker frame layout.

## [0.4.1] - 2026-11-13

Dependency refresh and the Rust 1.100 floor.

### Changed

- Dependencies: `rusqlite` 0.40 → 0.42 (bundled SQLite 3.53 → 3.54.1) and a
  lockfile refresh (`toml` 1.2, `proptest` 1.12, `signal-hook` 0.4.6, and
  transitive patches). The MSRV and the `msrv` CI job move to 1.100;
  `bincode` stays exact-pinned at 1.3.3.

## [0.4.0] - 2026-10-19

A palette of its own, and worktrees by name.

### Features

- Themes: `[theme]` selects a bundled palette and can override any role inline
  (`accent`, `dim`, `good`, `bad`, `warn`, `info`, `border`, `text`) with a
  named ANSI color, `color0`–`color255`, or `#rrggbb`. `bleed` — blackrose's
  rose / bone / ash look — is the default; `base` restores the 0.3.0 colors.
  `OVERDOSECD_THEME=base|bleed` picks a palette for one command. Values are
  parsed into typed colors at config load and rendered by overdosecd, so a
  theme can only change a foreground color; `never` and `NO_COLOR` still turn
  all color off.
- Worktrees: sibling checkouts are read live from `.git/worktrees/`, `info`
  lists them after the remote, and `ocd <project>:<branch>` jumps straight to
  the checkout on that branch. The colon form is resolved before matching
  (current checkout first, then siblings), so ordinary ranking is untouched;
  a worktree jump prints its path without recording a usage row.

### Changed

- The default look is now `bleed`: rose accents and borders, bone picker text,
  ash secondary text, ember warnings, leaf success. Existing output keeps its
  shape; `[theme] name = "base"` reproduces 0.3.0 exactly, except that CLI
  secondary text is now the dim palette color (bright black in `base`) instead
  of the faint attribute.
- `init` only emits the profile step when its switch was on at generation
  time, as before; re-run the `init` line after changing it.

### Internals

- New `src/theme.rs` owns color parsing and the role map; CLI renderers and
  the picker's `Palette` both draw through it instead of hardcoded
  `colored`/ratatui colors.
- `git.rs` gained the limited `worktrees_in` reader.

## [0.3.0] - 2026-10-12

One storage format, notes to remember projects by, and explicit entry hooks.

### Features

- Notes: `overdosecd note add|list|remove` attaches numbered single-line
  memories to a project; `info` and the picker's detail pane show them in
  order. Notes are display-only — never a matcher signal. SQLite schema v3
  stores them in their own table; a v1/v2 database migrates once with the
  usual `VACUUM INTO` backup.
- Entry profiles: `profile env add|remove`, `profile run set|clear`, and
  `profile show` manage variables exported and a command run when the `ocd`
  wrapper jumps into the project. `[general] hooks = true` (default `false`)
  plus re-running the `init` line enables applying them; the command is
  announced on stderr before it runs, a failing command only warns, and a
  profile that cannot be safely quoted is refused. Imports and scans never
  write a profile.
- JSON retirement: `projects.db` is the only index. A `projects.json` left by
  0.2.0 migrates once automatically on the next command, keeping the original
  as `projects.json.migrated-<timestamp>` (a corrupt one goes to
  `projects.json.corrupt-<timestamp>`); `overdosecd migrate` remains for doing
  it by hand and stays idempotent.
- `doctor` reports a legacy `projects.json` that was not migrated
  (`legacy:`), a stale `[storage] backend` config key, and control characters
  planted in notes, and shows the schema version (`v3`).

### Changed

- The retired `[storage] backend` key still parses and is ignored, so a 0.2.0
  config keeps loading; `doctor` points at it.
- A read-only data directory now fails reads too instead of degrading a jump
  to a warning: SQLite's write-ahead log needs write access beside the
  database.
- Picker performance: one shared fuzzy matcher, signal scoring against a
  pre-lowered view built once per query, ranking that never materializes
  names/paths the caller does not need, cached sort keys instead of
  per-comparison lowercasing, a lean load that skips the notes and profile
  columns on the query paths, and a redraw only when something changed. A
  100k-project two-word keystroke measures ~46 ms (was ~49 ms) and `list`
  ~356 ms (was ~399 ms) in a same-session comparison; the idle picker paints
  nothing.
- Internals: the `JsonStore`/`AnyStore` layer, the sidecar lock and the
  `fd-lock` dependency are gone and commands talk to `SqliteStore` directly;
  one `UPSERT` serves updates and inserts; `info`/`add` resolve each
  repository's git directory once; the duplicate-name tally and import
  planning are linear; the four output funnels share one guarded writer; dead
  helpers (`git::is_repo`, `Visit.first_seen`, `Visits::new`) were removed.

### Fixed

- `import autojump` no longer honors a relative `XDG_DATA_HOME` in its
  fallback: relative XDG values are ignored, as everywhere else and as the
  specification requires.

### Removed

- The JSON storage backend, the `projects.lock` sidecar lock, and the
  `[storage] backend` setting's effect (the key itself still parses).

## [0.2.0] - 2026-10-04

Git configs are read the way git reads them, and projects remember what kind of
project they are.

### Features

- `.git/config` reads honor `include.path` and `includeIf` (`gitdir:` and
  `gitdir/i:`) under fixed caps (8 files, 16 MiB merged, regular files only),
  and `url.<base>.insteadOf` rewrites apply by longest prefix. The `gitdir:`
  pattern subset is `*`, `**`, and `?`; character classes and `onbranch:` never
  match.
- Bare repositories are detected through `core.bare` or the
  `HEAD` + `objects/` + `refs/` layout.
- Projects remember their kind (`rust`, `node`, `python`, `go`, `unknown`),
  detected once from marker files at `add` (`--force` refreshes it). `info`
  gains `type:`, `list --type T` filters, picker rows carry a badge, and
  `doctor --refresh` re-detects it.
- SQLite schema v2 stores the kind. A v1 database migrates on its first
  writable open, after a consistent `VACUUM INTO` backup
  (`projects.db.v1-<timestamp>`); a read-only open reports the old version
  instead of migrating, and `doctor` shows the schema version.

### Fixed

- The palette's "add" action prefills its prompt (query, highlighted home
  result, or cwd) exactly like `Ctrl+a`, instead of opening it empty.
- `scan <root>...` resolves roots to their canonical path like `add`, so a
  symlinked root reports paths under its target.
- A `.git` file that is a FIFO is refused instead of blocking the read.

### Changed

- Internals: deduplicated the storage, paths, and config layers (one backup
  namer, one rebuildable-JSON read, one index-file and one schema-version
  helper, shared directory validation for `add`/`scan`/picker/`doctor --fix`),
  merged the alias/tag commands behind one shape, and folded small renderer
  and picker helpers. The CLI surface is unchanged.
- `doctor` reports a read-only index as its mode (`0400`) instead of both a
  read-only line and a mode line; `--refresh` now refreshes stored metadata
  (git remote and project kind), and its wording says "metadata".

## [0.1.0] - 2026-10-03

The first release under the overdosecd name: a rename of the predecessor
project, whose crate no longer exists. The command is `overdosecd`, the shell
wrapper is `ocd`, and the feature set is the mature one the predecessor had
shipped.

### Features

- Index and organize projects: `add`, `remove`, `rename`, `alias`, `tag`,
  `pin`/`unpin`, with git-aware matching by name, alias, tag, path, and remote
  (`owner/repo` slugs included).
- Jump with `overdosecd goto` and the `ocd` shell wrapper (`ocd`, `ocd <query>`
  with a picker fallback, `ocd --cmd` for scripts).
- Inspect with `list` (sortable, `--since`, width-aware, missing markers),
  `info` (branch, remote, timestamps, jump history), and `doctor`.
- Search beyond the index: the bounded `$HOME` fallback in the picker and
  `overdosecd scan <root>...` / `scan --home`.
- Import existing jumpers: `import zoxide`, `import autojump`, `import zsh-z`.
- Interactive picker (`ui`): inline viewport, live filter, action palette,
  marked-row batches, health view, detail pane; stdout carries only the chosen
  path.
- Optional `cd` hook and home-visit hints (`[general] hook`, `[general] hint`).
- Two storage backends: JSON and SQLite (`[storage] backend`), with `migrate`
  and the `usage` jump log.
- Linux only: a crate-root guard refuses to build elsewhere; releases are the
  crates.io publish plus GitHub release notes (no pre-built binaries).
