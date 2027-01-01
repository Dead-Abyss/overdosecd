# Security Policy

## Supported versions

Only the latest release on crates.io receives fixes. `main` is the development line and stays releasable.

| Version | Supported |
| ------- | --------- |
| 0.4.x   | ✅        |
| < 0.4   | ❌        |

## Reporting a vulnerability

Use GitHub's private vulnerability reporting (**Security → Report a vulnerability**). Please do not open a public issue. Reports get an acknowledgement within a few days, and the fix ships as a patch release with a `### Security` CHANGELOG entry.

## Threat model

overdosecd is local-first: no network, no telemetry, no subprocesses, and no configuration beyond the files it documents. The attack surfaces are all local:

- **(a) A cloned repository's contents.** Directory names, `.git/config`, `.git/HEAD`, and anything `include.path`/`includeIf` points at come with the repository. They never reach a terminal raw, never make overdosecd read an unbounded amount of data, and never choose where files are written. Config includes are followed under fixed budgets (eight files, regular files only, a bounded `insteadOf` rule count) and can steer only the sanitized remote display and the bare-repository heuristic — never a write path.
- **(b) A corrupted or planted data directory.** The database, home cache, and visit counters are read from disk and may predate the current guards. A stored value is untrusted exactly like a value typed on the command line.
- **(c) Another local user.** The data directory is created `0700` and the store files `0600`, so a second user cannot read the index or plant files beside it. If those modes are lost, `doctor` reports it. Store opens refuse symbolic links and any other non-regular file (FIFO, socket, device, directory) at the database or its `-wal`/`-shm`/`-journal` sidecars, and SQLite opens with `SQLITE_OPEN_NOFOLLOW` after canonicalizing the parent directory.
- **(d) Environment variables.** `$OVERDOSECD_DATA_DIR`, `$OVERDOSECD_CONFIG`, `$OVERDOSECD_COLOR`, `_ZO_DATA_DIR`, `$AUTOJUMP_DATA_DIR`, and `$ZSHZ_DATA` steer where overdosecd reads and writes. Path-shaped values must be absolute, and every path in an error message is escaped. `$XDG_DATA_HOME`/`$XDG_CONFIG_HOME` take precedence over `$HOME`.
- **(e) Text that reaches a terminal or a shell.** Display safety is a property of the renderer. Human-facing output escapes control characters, bidi controls, and never-visible characters; machine output (`goto`'s stdout, completion candidates) refuses them outright; and the output funnel rejects any escape sequence that is not one of overdosecd's own colour changes. Project names, aliases, tags, notes, paths, branches, and remotes obey the same rule no matter how they arrived. Shell completion quotes every dynamic candidate, so a hostile project name or branch cannot run a command when pasted.
- **(f) Entry profiles.** `overdosecd profile` and the wrapper's `enter` step turn a stored value into shell code the wrapper evaluates. The boundary: profiles are explicit and user-authored — nothing imported or scanned can register one; `[general] hooks` defaults to **off**; the command is shown on stderr before it runs; variable names must be shell identifiers; values and commands pass the control-character guard when written and when rendered; and the command text is shell-quoted before evaluation, so it cannot break out of its guard or drop the exports above it. A profile a planted database smuggles in is still arbitrary shell — the switch, explicit authoring, and the display-before-run notice are what keep that boundary, per the out-of-scope note below.
- **(g) Themes.** `[theme]` values are parsed into typed colours (a named ANSI colour, `color0`–`color255`, or `#rrggbb`) at config load. Only overdosecd renders them, and only as a foreground colour change; a config file cannot use a theme to smuggle an escape sequence. `never`/`NO_COLOR` disable every colour, and `$OVERDOSECD_THEME` accepts only `base` or `bleed`.

### Out of scope

- An attacker who can already write to the `0700` data directory owns the index by design (they can index any path). The link and mode checks raise the cost of turning that into a jump to an attacker-chosen directory; they do not make it impossible. With `[general] hooks` on, a database write is code execution on the next wrapper jump — which is why the switch is explicit, off by default, and profiles are shown as they run.
- `overdosecd import` reads third-party stores the user points it at; that is an explicit, documented action.
- Denial of service that requires actively racing the user's own process (for example, swapping a store file between two checks) is not considered a vulnerability: reads stay capped either way.

## Invariants

The rules that keep these guarantees are recorded in [AGENTS.md](AGENTS.md) and enforced by tests:

- `goto`/`ui` print only a path on stdout; a path a terminal would mangle is refused with exit `1` instead of escaped.
- No command's stdout or stderr carries a terminal control byte for any stored or live value (`NO_COLOR=1` in tests).
- A theme can only change a foreground colour; the output funnel still rejects every escape that is not an SGR sequence.
- Data directories, config paths, and store entries must be absolute. Store files are never opened through a symbolic link, and a non-regular file is refused before opening.
- Every read of a file from outside the tool is capped and requires a regular file.
- `projects.db` is written through one transaction at a time and created privately (`0600`); a legacy `projects.json` is moved aside once, never wiped, and a corrupt file is quarantined so two events in the same second cannot overwrite the first backup.
- `enter` emits only quoted values it validated and refuses — never escapes — a profile it cannot render. `[general] hooks` gates it, and a jump's exit status never depends on it.
- Shell completion quotes dynamic candidates; the `cd` hook and `enter` can never fail a `cd` or jump.

## Supply chain

CI runs `cargo deny` over the lockfile (advisories, licences, bans, sources); exceptions live in [`deny.toml`](deny.toml) with a reason. Third-party GitHub Actions are pinned to commit SHAs.
