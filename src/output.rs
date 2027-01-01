use std::io::IsTerminal;
use std::path::Path;

use chrono::{DateTime, Utc};
use clap::CommandFactory;
use colored::Colorize;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::cli::{Cli, Shell};
use crate::config;
use crate::doctor::{Issue, Report};
use crate::error::{Error, Result};
use crate::matcher::Match;
use crate::project::Project;
use crate::sanitize;
use crate::theme::{self, Role};

/// The output funnel: nothing may carry a terminal control sequence that
/// overdosecd itself did not emit as a colour change.
///
/// Renderers escape values before they get here ([`sanitize::text`]); this is
/// the backstop that turns a missed one into a refusal instead of a terminal
/// escape. A failed check means a renderer bug, so the error says so. The
/// line-oriented writers refuse embedded newlines too — a leaked `\n` would
/// break `goto`'s "only the path on stdout" contract — while the raw writers
/// accept them (the shell scripts and the debug/table listings are multi-line
/// by design).
fn guard(text: &str, allow_newlines: bool) -> Result<()> {
    let offending = if allow_newlines {
        sanitize::foreign_escape_multiline(text)
    } else {
        sanitize::foreign_escape(text)
    };
    match offending {
        Some(_) => Err(Error::UnsafeOutput),
        None => Ok(()),
    }
}

/// The one writer behind every stdout/stderr funnel: the guard runs first, so
/// a missed renderer fails closed instead of leaking an escape.
fn write_to(
    mut stream: impl std::io::Write,
    text: &str,
    trailing_newline: bool,
    allow_newlines: bool,
) -> Result<()> {
    guard(text, allow_newlines)?;
    if trailing_newline {
        writeln!(stream, "{text}")?;
    } else {
        stream.write_all(text.as_bytes())?;
    }
    Ok(())
}

/// Writes a line to stdout, turning broken pipes into an error that `main`
/// can exit quietly on.
pub fn print_line(text: &str) -> Result<()> {
    write_to(std::io::stdout().lock(), text, true, false)
}

/// Writes raw text (no trailing newline added) to stdout.
pub fn print(text: &str) -> Result<()> {
    write_to(std::io::stdout().lock(), text, false, true)
}

/// Writes raw text (no trailing newline added) to stderr through the same
/// guard as stdout.
pub fn print_stderr(text: &str) -> Result<()> {
    write_to(std::io::stderr().lock(), text, false, true)
}

/// Writes a line to stderr through the same guard as stdout.
pub fn print_stderr_line(text: &str) -> Result<()> {
    write_to(std::io::stderr().lock(), text, true, false)
}

/// Validates a jump target for `cd "$(...)"` (`goto` and `ui`).
///
/// Refuses relative paths (violating `SECURITY.md`'s absolute-path
/// invariant), non-UTF-8 paths, and paths with control/invisible characters —
/// never escaping them, because an escaped path would be a wrong path.
pub fn require_jump_path(path: &Path) -> Result<&str> {
    let Some(rendered) = path.to_str() else {
        return Err(Error::NonUtf8Path(path.to_path_buf()));
    };
    if !path.is_absolute() {
        return Err(Error::RelativePath {
            kind: "jump target",
            value: rendered.to_owned(),
        });
    }
    if sanitize::contains_dangerous(rendered) {
        return Err(Error::UnsafePath(rendered.to_owned()));
    }
    Ok(rendered)
}

/// Prints a validated jump target line for `cd "$(...)"`.
pub fn print_jump_path(path: &Path) -> Result<()> {
    print_line(require_jump_path(path)?)
}

/// The terminal's width in columns, or `None` when stdout is not a tty (or the
/// size cannot be determined). Piped output is never truncated, so it stays
/// complete for scripts.
pub fn terminal_width() -> Option<usize> {
    if !std::io::stdout().is_terminal() {
        return None;
    }
    if let Ok((columns, _)) = ratatui::crossterm::terminal::size()
        && columns > 0
    {
        return Some(usize::from(columns));
    }
    // Some terminals report a zero row count, which hides the size from the
    // ioctl; fall back to the conventional `COLUMNS` variable when exported.
    parse_width(std::env::var("COLUMNS").ok().as_deref())
}

/// Parses a `COLUMNS`-style width: garbage and zero mean "unknown".
fn parse_width(value: Option<&str>) -> Option<usize> {
    value
        .and_then(|columns| columns.trim().parse().ok())
        .filter(|width| *width > 0)
}

/// Whether the optional `cd` wrapper is installed: `[general] hook` records
/// jumps into indexed projects, `[general] hint` counts visits to the ones
/// that are not indexed, and `[general] hooks` applies entry profiles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HookSettings {
    pub record: bool,
    pub hint: bool,
    pub enter: bool,
}

impl HookSettings {
    pub fn any(self) -> bool {
        self.record || self.hint
    }
}

/// The shell function that makes `ocd` a jump command, plus its completion
/// registration.
pub fn init_script(shell: Shell, hooks: HookSettings) -> String {
    let commands = passthrough_commands();
    match shell {
        Shell::Bash => {
            bash_zsh_script("bash", &commands, &embed(BASH_COMPLETION, &commands), hooks)
        }
        Shell::Zsh => bash_zsh_script("zsh", &commands, &embed(ZSH_COMPLETION, &commands), hooks),
        Shell::Fish => fish_script(&commands, hooks),
    }
}

/// The optional `cd` wrapper, appended to the shell integration when
/// `[general] hook` or `[general] hint` is on.
const HOOK_SCRIPT: &str = r#"
# Optional cd hook ([general] hook / hint in config.toml): a plain cd records
# a jump into an indexed project, and visits to directories that are not
# indexed are counted. cd's behavior and exit status are unchanged.
cd() {
  # The hook may print one hint line, but its status must never leak: a
  # non-zero hook would make a successful `cd` look failed to `set -e` and
  # `&&` chains.
  builtin cd "$@" || return
  command overdosecd hook || true
  return 0
}
"#;

/// The fish spelling of [`HOOK_SCRIPT`].
const FISH_HOOK_SCRIPT: &str = r#"
# Optional cd hook ([general] hook / hint in config.toml): a plain cd records
# a jump into an indexed project, and visits to directories that are not
# indexed are counted. cd's behavior and exit status are unchanged.
function cd --description 'cd, with a overdosecd hook'
    builtin cd $argv
    or return
    command overdosecd hook
    return 0
end
"#;

impl From<Shell> for clap_complete::Shell {
    fn from(shell: Shell) -> Self {
        match shell {
            Shell::Bash => clap_complete::Shell::Bash,
            Shell::Zsh => clap_complete::Shell::Zsh,
            Shell::Fish => clap_complete::Shell::Fish,
        }
    }
}

/// A static completion script for the `overdosecd` binary itself.
pub fn completion_script(shell: Shell) -> String {
    let mut command = Cli::command();
    let name = command.get_name().to_owned();
    let generator: clap_complete::Shell = shell.into();
    let mut script = Vec::new();
    clap_complete::generate(generator, &mut command, name, &mut script);
    // `clap_complete` writes text, so this cannot fail; a normal command path
    // must not panic even if that ever changes.
    match String::from_utf8(script) {
        Ok(script) => script,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

/// Subcommands and flags the wrapper forwards to the binary instead of
/// treating as a jump query. Generated from clap so it cannot drift; hidden
/// commands (the completion helper) are excluded so they stay valid project
/// names.
fn passthrough_commands() -> Vec<String> {
    let mut names: Vec<String> = Cli::command()
        .get_subcommands()
        .filter(|command| !command.is_hide_set())
        .flat_map(|command| {
            std::iter::once(command.get_name().to_owned())
                .chain(command.get_all_aliases().map(str::to_owned))
        })
        .chain(["help", "--help", "-h", "--version", "-V"].map(str::to_owned))
        .collect();
    names.sort();
    names.dedup();
    names
}

fn bash_zsh_script(
    shell_word: &str,
    commands: &[String],
    completion: &str,
    hooks: HookSettings,
) -> String {
    let commands = commands.join("|");
    let hook = if hooks.any() { HOOK_SCRIPT } else { "" };
    // `[general] hooks`: after every jump's `cd`, the profile step runs in
    // this shell. Omitted entirely unless the switch was on at init time.
    let enter = if hooks.enter {
        format!("\n  eval \"$(command overdosecd enter {shell_word} -- \"$target\")\"")
    } else {
        String::new()
    };
    format!(
        r#"# overdosecd shell integration (bash / zsh)
ocd() {{
  local target track=""

  # Optional leading --no-track applies to jumps and the picker.
  if [ "$#" -gt 0 ] && [ "$1" = "--no-track" ]; then
    track="--no-track"
    shift
  fi

  # Bare `ocd`, `ocd ui`, and `ocd --ui` open the picker and jump to whatever
  # Enter chose. The picker draws in the terminal, so stdout carries only the
  # selected path.
  if [ "$#" -eq 0 ]; then
    target="$(command overdosecd ui ${{track:+"$track"}})" || return 1
    builtin cd -- "$target" || return 1{enter}
    return 0
  fi

  # `ocd -` (and `ocd --no-track -`) jumps straight to the previous project;
  # surface its error directly instead of falling back to the picker with `-`.
  if [ "$#" -eq 1 ] && [ "$1" = "-" ]; then
    target="$(command overdosecd goto ${{track:+"$track"}} -- -)" || return 1
    builtin cd -- "$target" || return 1{enter}
    return 0
  fi

  if [ -z "$track" ]; then
    case "$1" in
      --cmd)
        # Terminal-command mode: run the CLI, never a picker, never a cd.
        shift
        if [ "$#" -eq 0 ]; then
          command overdosecd --help
          return $?
        fi
        case "$1" in
          {commands})
            command overdosecd "$@"
            ;;
          *)
            command overdosecd goto -- "$@"
            ;;
        esac
        return $?
        ;;
      ui|--ui)
        shift
        target="$(command overdosecd ui "$@")" || return 1
        builtin cd -- "$target" || return 1{enter}
        return 0
        ;;
      goto)
        # `ocd goto <name>` jumps, matching a plain query; `ocd --cmd goto`
        # and raw `overdosecd goto` stay print-only for scripts. Flags after
        # `goto` (`--help`, `--no-track`, `--confident`, `--`) pass through;
        # only a plain word gets the `--` guard (a `-name` needs its own `--`).
        shift
        case "${{1:-}}" in
          --help|-h|--version|-V)
            command overdosecd goto ${{track:+"$track"}} "$@"
            return $?
            ;;
          -*) target="$(command overdosecd goto ${{track:+"$track"}} "$@")" || return 1 ;;
          *) target="$(command overdosecd goto ${{track:+"$track"}} -- "$@")" || return 1 ;;
        esac
        builtin cd -- "$target" || return 1{enter}
        return 0
        ;;
      {commands})
        command overdosecd "$@"
        return $?
        ;;
    esac
  else
    case "$1" in
      ui|--ui)
        shift
        target="$(command overdosecd ui "$track" "$@")" || return 1
        builtin cd -- "$target" || return 1{enter}
        return 0
        ;;
      goto)
        shift
        case "${{1:-}}" in
          --help|-h|--version|-V)
            command overdosecd goto "$track" "$@"
            return $?
            ;;
          -*) target="$(command overdosecd goto "$track" "$@")" || return 1 ;;
          *) target="$(command overdosecd goto "$track" -- "$@")" || return 1 ;;
        esac
        builtin cd -- "$target" || return 1{enter}
        return 0
        ;;
    esac
  fi

  # A jump query: jump when the index is confident, otherwise open the
  # picker with the query typed in. Scripts (no stdin tty) keep plain
  # `goto` and its messages.
  if [ -t 0 ]; then
    if target="$(command overdosecd goto --confident ${{track:+"$track"}} -- "$@" 2>/dev/null)"; then
      builtin cd -- "$target" || return 1{enter}
      return 0
    fi
    target="$(IFS=' '; command overdosecd ui ${{track:+"$track"}} --query="$*")" || return 1
    builtin cd -- "$target" || return 1{enter}
    return 0
  else
    target="$(command overdosecd goto ${{track:+"$track"}} -- "$@")" || return 1
    builtin cd -- "$target" || return 1{enter}
    return 0
  fi
}}
{hook}{completion}"#
    )
}

/// Bash completion for `ocd`: subcommands and jump queries on the first word,
/// leading `--cmd` and `--no-track` flags, subcommands after `--cmd`, picker
/// or queries after `--no-track`, and `overdosecd complete` for everything else.
const BASH_COMPLETION: &str = r#"
# Jump-query completion: subcommands for the first word, then names, aliases,
# and tags from `overdosecd complete`.
_ocd() {
  local current candidate start=1 repo prefix line_prefix quoted
  # Callers may run with a custom IFS (or `set -u`): restore the default
  # word-splitting for `compgen`, and treat unset array slots as empty.
  local IFS=$' \t\n'
  current="${COMP_WORDS[COMP_CWORD]:-}"
  COMPREPLY=()

  if [ "${COMP_WORDS[1]:-}" = "--cmd" ]; then
    if [ "$COMP_CWORD" -eq 2 ]; then
      COMPREPLY=($(compgen -W "%COMMANDS%" -- "$current"))
    fi
    return
  fi

  if [ "${COMP_WORDS[1]:-}" = "--no-track" ]; then
    start=2
  fi

  # Default COMP_WORDBREAKS splits `repo:branch` on `:`, so `ocd repo:<TAB>`
  # arrives as `(ocd repo :)` and `ocd repo:fi<TAB>` as `(ocd repo : fi)`.
  # Readline inserts only the part after `:`, so strip `${repo}:` from replies.
  if [ "${COMP_WORDS[start + 1]:-}" = ":" ] && { [ "$COMP_CWORD" -eq $((start + 1)) ] || [ "$COMP_CWORD" -eq $((start + 2)) ]; }; then
    repo="${COMP_WORDS[start]:-}"
    if [ "$COMP_CWORD" -eq $((start + 1)) ]; then
      prefix="${repo}:"
    else
      prefix="${repo}:${current}"
    fi
    line_prefix="${COMP_LINE:0:COMP_POINT}"
    case "$line_prefix" in
      *"${prefix}")
        while IFS= read -r candidate; do
          case "$candidate" in
            "${repo}:"*)
              # Readline pastes COMPREPLY verbatim: quote metacharacters and
              # spaces so a hostile branch name cannot run shell code.
              printf -v quoted '%q' "${candidate#"${repo}:"}"
              COMPREPLY+=("$quoted")
              ;;
          esac
        done < <(command overdosecd complete -- "$prefix")
        return
        ;;
    esac
  fi

  if [ "${COMP_WORDS[1]:-}" = "--no-track" ] && [ "$COMP_CWORD" -eq 2 ]; then
    case "$current" in
      -*)
        COMPREPLY=($(compgen -W "--ui" -- "$current"))
        ;;
      *)
        COMPREPLY=($(compgen -W "ui" -- "$current"))
        while IFS= read -r candidate; do
          printf -v quoted '%q' "$candidate"
          COMPREPLY+=("$quoted")
        done < <(command overdosecd complete -- "$current")
        ;;
    esac
    return
  fi

  if [ "$COMP_CWORD" -eq 1 ]; then
    case "$current" in
      -*)
        COMPREPLY=($(compgen -W "--cmd --no-track --ui --help -h --version -V" -- "$current"))
        return
        ;;
    esac
    COMPREPLY=($(compgen -W "%COMMANDS%" -- "$current"))
    while IFS= read -r candidate; do
      printf -v quoted '%q' "$candidate"
      COMPREPLY+=("$quoted")
    done < <(command overdosecd complete -- "$current")
  fi
}
complete -F _ocd ocd
"#;

fn embed(template: &str, commands: &[String]) -> String {
    template.replace("%COMMANDS%", &commands.join(" "))
}

/// Zsh completion for `ocd`, registered only after `compinit` has run so
/// `eval "$(overdosecd init zsh)"` stays clean and silent.
const ZSH_COMPLETION: &str = r#"
# Jump-query completion: subcommands for the first word, then names, aliases,
# and tags from `overdosecd complete`.
_ocd() {
  local -a candidates
  local current
  current="${(Q)words[CURRENT]}"

  if [[ "${words[2]}" == "--cmd" ]]; then
    if (( CURRENT == 3 )); then
      candidates+=(%COMMANDS%)
    fi
  elif [[ "${words[2]}" == "--no-track" ]]; then
    if (( CURRENT == 3 )); then
      if [[ "$current" == -* ]]; then
        candidates=(--ui)
      else
        candidates+=(ui)
        candidates+=(${(f)"$(command overdosecd complete -- "$current")"})
      fi
    fi
  elif (( CURRENT == 2 )); then
    if [[ "$current" == -* ]]; then
      candidates=(--cmd --no-track --ui --help -h --version -V)
    else
      candidates+=(%COMMANDS%)
      candidates+=(${(f)"$(command overdosecd complete -- "$current")"})
    fi
  fi

  compadd -a candidates
}
if (( $+functions[compdef] )); then
  compdef _ocd ocd
fi
"#;

fn fish_script(commands: &[String], hooks: HookSettings) -> String {
    let completion = embed(FISH_COMPLETION, commands);
    let commands = commands.join(" ");
    let hook = if hooks.any() { FISH_HOOK_SCRIPT } else { "" };
    // `[general] hooks`: after every jump's `cd`, the profile is sourced into
    // this shell. Omitted entirely unless the switch was on at init time.
    let enter = if hooks.enter {
        "\n        command overdosecd enter fish -- $target | source"
    } else {
        ""
    };
    format!(
        r#"# overdosecd shell integration (fish)
function ocd
    # Optional leading --no-track applies to jumps and the picker.
    set -l track
    if test (count $argv) -gt 0; and test "$argv[1]" = "--no-track"
        set track --no-track
        set argv $argv[2..-1]
    end

    # Bare `ocd`, `ocd ui`, and `ocd --ui` open the picker and jump to whatever
    # Enter chose. The picker draws in the terminal, so stdout carries only the
    # selected path.
    if test (count $argv) -eq 0
        set -l target (command overdosecd ui $track)
        or return 1
        builtin cd -- $target
        or return 1{enter}
        return 0
    end

    # `ocd -` (and `ocd --no-track -`) jumps straight to the previous project;
    # surface its error directly instead of falling back to the picker with `-`.
    if test (count $argv) -eq 1; and test "$argv[1]" = "-"
        set -l target (command overdosecd goto $track -- -)
        or return 1
        builtin cd -- $target
        or return 1{enter}
        return 0
    end

    if test (count $track) -eq 0
        switch $argv[1]
            case --cmd
                # Terminal-command mode: run the CLI, never a picker, never a cd.
                set -l cmd $argv[2..-1]
                if test (count $cmd) -eq 0
                    command overdosecd --help
                    return $status
                end
                switch $cmd[1]
                    case {commands}
                        command overdosecd $cmd
                    case '*'
                        command overdosecd goto -- $cmd
                end
                return $status
            case ui --ui
                set -l target (command overdosecd ui $argv[2..-1])
                or return 1
                builtin cd -- $target
                or return 1{enter}
                return 0
            case goto
                # `ocd goto <name>` jumps; flags after `goto` pass through,
                # only a plain word gets the `--` guard.
                set -l gargs $argv[2..-1]
                if test (count $gargs) -ge 1
                    switch "$gargs[1]"
                        case --help -h --version -V
                            command overdosecd goto $gargs
                            return $status
                    end
                end
                if test (count $gargs) -ge 1; and string match -q -- "-*" "$gargs[1]"
                    set -l target (command overdosecd goto $gargs)
                    or return 1
                    builtin cd -- $target
                    or return 1{enter}
                else
                    set -l target (command overdosecd goto -- $gargs)
                    or return 1
                    builtin cd -- $target
                    or return 1{enter}
                end
                return 0
            case {commands}
                command overdosecd $argv
                return $status
        end
    else
        switch $argv[1]
            case ui --ui
                set -l target (command overdosecd ui $track $argv[2..-1])
                or return 1
                builtin cd -- $target
                or return 1{enter}
                return 0
            case goto
                set -l gargs $argv[2..-1]
                if test (count $gargs) -ge 1
                    switch "$gargs[1]"
                        case --help -h --version -V
                            command overdosecd goto $track $gargs
                            return $status
                    end
                end
                if test (count $gargs) -ge 1; and string match -q -- "-*" "$gargs[1]"
                    set -l target (command overdosecd goto $track $gargs)
                    or return 1
                    builtin cd -- $target
                    or return 1{enter}
                else
                    set -l target (command overdosecd goto $track -- $gargs)
                    or return 1
                    builtin cd -- $target
                    or return 1{enter}
                end
                return 0
        end
    end

    # A jump query: jump when the index is confident, otherwise open
    # the picker with the query typed in; scripts (no tty on stdin)
    # keep plain `goto`.
    if isatty stdin
        set -l target (command overdosecd goto --confident $track -- $argv 2>/dev/null)
        if test $status -eq 0
            builtin cd -- $target
            or return 1{enter}
            return 0
        end
        set -l query (string join ' ' -- $argv)
        set target (command overdosecd ui $track --query="$query")
        or return 1
        builtin cd -- $target
        or return 1{enter}
        return 0
    else
        set -l target (command overdosecd goto $track -- $argv)
        or return 1
        builtin cd -- $target
        or return 1{enter}
        return 0
    end
end
{hook}{completion}"#
    )
}

/// Fish completion for `ocd` (shipped unverified: fish is not installed on the
/// development machine, so only the syntax is reviewed).
const FISH_COMPLETION: &str = r#"
# Jump-query completion: subcommands for the first word, then names, aliases,
# and tags from `overdosecd complete`.
complete -c ocd -f -n 'test (count (commandline -opc)) -eq 1; and not string match -q -- "-*" (commandline -ct)' -a '%COMMANDS% --cmd'
complete -c ocd -f -n 'test (count (commandline -opc)) -eq 1; and not string match -q -- "-*" (commandline -ct)' -a '(command overdosecd complete -- (commandline -ct))'
complete -c ocd -f -n 'set -l opc (commandline -opc); test (count $opc) -eq 1; and string match -q -- "-*" (commandline -ct)' -a '%COMMANDS% --cmd --no-track --ui --help -h --version -V'
complete -c ocd -f -n 'set -l opc (commandline -opc); test (count $opc) -eq 2; and test "$opc[2]" = --cmd' -a '%COMMANDS%'
complete -c ocd -f -n 'set -l opc (commandline -opc); test (count $opc) -eq 2; and test "$opc[2]" = --no-track; and string match -q -- "-*" (commandline -ct)' -a '--ui'
complete -c ocd -f -n 'set -l opc (commandline -opc); test (count $opc) -eq 2; and test "$opc[2]" = --no-track; and not string match -q -- "-*" (commandline -ct)' -a 'ui'
complete -c ocd -f -n 'set -l opc (commandline -opc); test (count $opc) -eq 2; and test "$opc[2]" = --no-track; and not string match -q -- "-*" (commandline -ct)' -a '(command overdosecd complete -- (commandline -ct))'
"#;

/// Replaces a home prefix with `~` for display, escaping anything a terminal
/// would interpret (paths can arrive from a planted index).
pub fn shorten_home(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && let Ok(stripped) = path.strip_prefix(home)
    {
        if stripped.as_os_str().is_empty() {
            return "~".to_owned();
        }
        return sanitize::text(&format!("~/{}", stripped.display()));
    }
    sanitize::text(&path.display().to_string())
}

/// Human-readable age such as `5m ago` or `3d ago`; older than a month it
/// falls back to an absolute date.
pub fn relative_time(when: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let delta = now.signed_duration_since(when);
    let minutes = delta.num_minutes();
    if minutes < 1 {
        "just now".to_owned()
    } else if minutes < 60 {
        format!("{minutes}m ago")
    } else if delta.num_hours() < 24 {
        format!("{}h ago", delta.num_hours())
    } else if delta.num_days() < 30 {
        format!("{}d ago", delta.num_days())
    } else {
        when.format("%Y-%m-%d").to_string()
    }
}

/// How a table cell is colored. Kept apart from the text so truncated cells
/// keep their tone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Plain,
    Dim,
    Red,
    Yellow,
}

impl Tone {
    fn paint(self, text: &str) -> String {
        match self {
            Tone::Plain => text.to_owned(),
            Tone::Dim => role(Role::Dim, text),
            Tone::Red => role(Role::Bad, text),
            Tone::Yellow => role(Role::Warn, text),
        }
    }
}

/// Paints one CLI fragment through the active theme.
fn role(role: Role, text: &str) -> String {
    theme::active().paint(role, text)
}

struct Cell {
    plain: String,
    tone: Tone,
}

/// Column floors for [`format_projects`]: how far a column may shrink before
/// the next one in the priority order starts giving up space.
const MIN_NAME_WIDTH: usize = 6;
const MIN_PATH_WIDTH: usize = 12;
const MIN_LIST_WIDTH: usize = 8;

/// Display width of `text` in terminal cells (CJK and emoji count as two).
fn display_width(text: &str) -> usize {
    UnicodeWidthStr::width(text)
}

/// Truncates `text` to at most `max` display columns, eliding the middle as
/// `head…tail` so both ends stay visible. Wide characters that would straddle
/// the boundary are dropped rather than split.
fn truncate_to(text: &str, max: usize) -> String {
    if display_width(text) <= max {
        return text.to_owned();
    }
    if max == 0 {
        return String::new();
    }
    if max == 1 {
        return "…".to_owned();
    }

    // Bias the budget toward the tail: for paths the identifying part is the
    // final component.
    let tail_budget = (max - 1) * 2 / 3;
    let head_budget = max - 1 - tail_budget;
    format!(
        "{}…{}",
        take_prefix(text, head_budget),
        take_suffix(text, tail_budget)
    )
}

/// Path-flavored truncation: keeps the final component intact where possible
/// and cuts the head back to a component boundary (`~/code…/overdosecd`).
fn truncate_path(text: &str, max: usize) -> String {
    if display_width(text) <= max {
        return text.to_owned();
    }
    let last = text.rsplit('/').next().unwrap_or(text);
    let last_width = display_width(last);
    // `…` plus `/last` must fit; otherwise this strategy cannot help.
    if last.is_empty() || last_width + 2 > max {
        return truncate_to(text, max);
    }

    let tail = format!("/{last}");
    let head_budget = max - 1 - (last_width + 1);
    let mut head = take_prefix(text, head_budget);
    if let Some(position) = head.rfind('/') {
        head.truncate(position);
    }
    format!("{head}…{tail}")
}

/// The longest prefix of `text` that fits in `budget` display columns.
fn take_prefix(text: &str, budget: usize) -> String {
    let mut used = 0;
    let mut out = String::new();
    for character in text.chars() {
        let width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + width > budget {
            break;
        }
        used += width;
        out.push(character);
    }
    out
}

/// The longest suffix of `text` that fits in `budget` display columns.
fn take_suffix(text: &str, budget: usize) -> String {
    let mut used = 0;
    let mut start = text.len();
    for (index, character) in text.char_indices().rev() {
        let width = UnicodeWidthChar::width(character).unwrap_or(0);
        if used + width > budget {
            break;
        }
        used += width;
        start = index;
    }
    text[start..].to_owned()
}

/// Shrinks `widths` until the table fits `budget`, giving space up in
/// `priority` order and never below `floors`. Columns not worth truncating
/// (the short `LAST USED` column) get `usize::MAX` as their floor.
fn shrink_to_budget(widths: &mut [usize], floors: &[usize], priority: &[usize], budget: usize) {
    let separators = 2 * widths.len().saturating_sub(1);
    let overflow =
        |widths: &[usize]| (widths.iter().sum::<usize>() + separators).saturating_sub(budget);

    // Two passes: give space up in priority order, first down to each
    // column's floor, then (absurdly narrow terminal) down to one cell.
    for pass in 0..2 {
        for &index in priority {
            let excess = overflow(widths);
            if excess == 0 {
                return;
            }
            let floor = if pass == 0 { floors[index] } else { 1 };
            let give = excess.min(widths[index].saturating_sub(floor));
            widths[index] -= give;
        }
    }
}

/// Renders projects as an aligned table; aliases/tags columns appear only
/// when at least one project uses them. When `width` is given (a tty), the
/// table is truncated to fit it; piped output passes `None` and stays whole.
///
/// Test convenience with a fresh existence check per project; `list` passes
/// its own flags to [`format_projects_with_missing`] so it stats once.
#[cfg(test)]
fn format_projects(projects: &[Project], home: Option<&Path>, width: Option<usize>) -> String {
    let missing: Vec<bool> = projects
        .iter()
        .map(|project| !project.path.exists())
        .collect();
    format_projects_with_missing(projects, &missing, home, width)
}

/// [`format_projects`] with the existence check already done by the caller,
/// so `list` can share one stat per project between its hiding filter and the
/// `!` markers instead of re-checking the filesystem on every pass.
///
/// `missing` must be aligned with `projects`.
pub fn format_projects_with_missing(
    projects: &[Project],
    missing: &[bool],
    home: Option<&Path>,
    width: Option<usize>,
) -> String {
    debug_assert_eq!(projects.len(), missing.len(), "aligned existence flags");
    if projects.is_empty() {
        return String::new();
    }

    let show_aliases = projects.iter().any(|project| !project.aliases.is_empty());
    let show_tags = projects.iter().any(|project| !project.tags.is_empty());
    let now = Utc::now();

    let mut header: Vec<String> = vec!["NAME".into(), "PATH".into()];
    if show_aliases {
        header.push("ALIASES".into());
    }
    if show_tags {
        header.push("TAGS".into());
    }
    header.push("LAST USED".into());

    let mut rows: Vec<Vec<Cell>> = Vec::with_capacity(projects.len());
    for (project, &missing) in projects.iter().zip(missing) {
        let mut marker = String::new();
        if project.pinned {
            marker.push('★');
        }
        if missing {
            marker.push('!');
        }
        let name = sanitize::text(&project.name);
        let name_plain = if marker.is_empty() {
            name
        } else {
            format!("{marker} {name}")
        };

        let name_tone = if missing {
            Tone::Red
        } else if project.pinned {
            Tone::Yellow
        } else {
            Tone::Plain
        };

        let path_plain = shorten_home(&project.path, home);
        let path_tone = if missing { Tone::Red } else { Tone::Dim };

        let last = project
            .last_used_at
            .map_or_else(|| "never".to_owned(), |when| relative_time(when, now));

        let mut cells = vec![
            Cell {
                plain: name_plain,
                tone: name_tone,
            },
            Cell {
                plain: path_plain,
                tone: path_tone,
            },
        ];
        if show_aliases {
            cells.push(Cell {
                plain: join_or_dash(&project.aliases),
                tone: Tone::Dim,
            });
        }
        if show_tags {
            cells.push(Cell {
                plain: join_or_dash(&project.tags),
                tone: Tone::Dim,
            });
        }
        cells.push(Cell {
            plain: last,
            tone: Tone::Plain,
        });
        rows.push(cells);
    }

    let mut widths: Vec<usize> = header.iter().map(|title| display_width(title)).collect();
    for row in &rows {
        for (index, cell) in row.iter().enumerate() {
            widths[index] = widths[index].max(display_width(&cell.plain));
        }
    }
    if let Some(budget) = width {
        let mut floors = vec![MIN_NAME_WIDTH, MIN_PATH_WIDTH];
        if show_aliases {
            floors.push(MIN_LIST_WIDTH);
        }
        if show_tags {
            floors.push(MIN_LIST_WIDTH);
        }
        floors.push(usize::MAX); // LAST USED stays whole.

        // The path gives up space first, then aliases/tags, then the name.
        let mut priority = vec![1];
        if show_aliases {
            priority.push(2);
        }
        if show_tags {
            priority.push(if show_aliases { 3 } else { 2 });
        }
        priority.push(0);
        priority.push(widths.len() - 1);

        shrink_to_budget(&mut widths, &floors, &priority, budget);
    }

    // The path column cuts differently: keep its final component.
    let truncate = |index: usize, text: &str, max: usize| -> String {
        if index == 1 {
            truncate_path(text, max)
        } else {
            truncate_to(text, max)
        }
    };

    let mut out = String::new();
    // Final clamp: `shrink_to_budget` can give every column down to one cell
    // and the separators still exceed an absurdly narrow budget. This keeps
    // the hard promise — nothing wider than the terminal — by clipping while
    // the line is assembled (a colored string cannot be re-measured after the
    // fact, so the plain text is what gets truncated).
    let mut used = 0usize;
    for (index, title) in header.iter().enumerate() {
        let separator = if index > 0 { 2 } else { 0 };
        let room = width.map(|budget| budget.saturating_sub(used + separator));
        if room == Some(0) {
            break;
        }
        if index > 0 {
            out.push_str("  ");
            used += separator;
        }
        let max = room.map_or(widths[index], |room| widths[index].min(room));
        let truncated = truncate(index, title, max);
        let padding = widths[index]
            .min(max)
            .saturating_sub(display_width(&truncated));
        out.push_str(&truncated.bold().to_string());
        out.push_str(&" ".repeat(padding));
        used += display_width(&truncated) + padding;
    }
    let end = out.trim_end().len();
    out.truncate(end);
    out.push('\n');

    for row in &rows {
        let mut used = 0usize;
        for (index, cell) in row.iter().enumerate() {
            let separator = if index > 0 { 2 } else { 0 };
            let room = width.map(|budget| budget.saturating_sub(used + separator));
            if room == Some(0) {
                break;
            }
            if index > 0 {
                out.push_str("  ");
                used += separator;
            }
            let max = room.map_or(widths[index], |room| widths[index].min(room));
            let truncated = truncate(index, &cell.plain, max);
            let padding = widths[index]
                .min(max)
                .saturating_sub(display_width(&truncated));
            out.push_str(&cell.tone.paint(&truncated));
            out.push_str(&" ".repeat(padding));
            used += display_width(&truncated) + padding;
        }
        let end = out.trim_end().len();
        out.truncate(end);
        out.push('\n');
    }

    if missing.iter().any(|&flag| flag) {
        let legend = "! = directory missing";
        out.push('\n');
        // The legend is a line too: keep the "nothing wider than the
        // terminal" promise for it as well.
        out.push_str(&match width {
            Some(budget) => truncate_to(legend, budget),
            None => legend.to_owned(),
        });
        out.push('\n');
    }

    out
}

/// The `--debug` view of a query: every ranked candidate with its match
/// reason and score. Printed to stderr so `goto`'s stdout stays a bare path.
pub fn format_debug(query: &str, ranked: &[Match], home: Option<&Path>) -> String {
    let query = sanitize::text(query);
    let mut out = String::new();
    if ranked.is_empty() {
        return format!("debug: no candidates for `{query}`\n");
    }

    let noun = plural(ranked.len(), "candidate", "candidates");
    out.push_str(&format!("debug: {} {noun} for `{query}`\n", ranked.len()));
    for (position, candidate) in ranked.iter().enumerate() {
        out.push_str(&format!(
            "  {}. {} -> {} ({}, score {})\n",
            position + 1,
            sanitize::text(&candidate.name),
            shorten_home(&candidate.path, home),
            candidate.reason.label(),
            candidate.score,
        ));
        // Multi-term queries show what each word contributed; single-word
        // output stays exactly as it always was.
        if candidate.terms.len() > 1 {
            for hit in &candidate.terms {
                out.push_str(&format!(
                    "     `{}` -> {} (signal {})\n",
                    sanitize::text(&hit.term),
                    hit.reason.label(),
                    hit.signal,
                ));
            }
        }
    }
    out
}

pub(crate) fn join_or_dash(values: &[String]) -> String {
    if values.is_empty() {
        "-".to_owned()
    } else {
        sanitize::text(&values.join(", "))
    }
}

/// The column where `info` values start (`last used:` is the longest label).
const INFO_LABEL_WIDTH: usize = 10;

/// Renders one `info` row: a dim, fixed-width label column followed by a
/// plain value.
///
/// Both halves are interpolated raw, so callers escape live values with
/// [`sanitize::text`]/[`sanitize::path`] first (pre-painted values keep their
/// SGR); the output funnel refuses a missed one instead of printing it.
pub fn info_line(label: &str, value: &str) -> String {
    let padding = INFO_LABEL_WIDTH.saturating_sub(display_width(label)) + 1;
    format!("{}{}{value}", role(Role::Dim, label), " ".repeat(padding))
}

/// Picks the singular or plural noun for `count`: the one place the CLI's
/// counted output lines choose their wording.
pub(crate) fn plural<'a>(count: usize, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

/// Renders timestamps as one relative-time line, preserving slice order
/// (newest first from `recent_uses`); empty when there is nothing to show.
/// Shared by `info`'s history row and the picker's details pane.
pub(crate) fn format_times(times: &[DateTime<Utc>], now: DateTime<Utc>) -> String {
    times
        .iter()
        .map(|when| relative_time(*when, now))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One-line description of the effective config file for the `doctor` header.
fn describe_config(status: &config::Status, home: Option<&Path>) -> String {
    match status {
        config::Status::Loaded { path } => shorten_home(path, home),
        config::Status::Defaults { path: Some(path) } => {
            format!(
                "{} (not found; built-in defaults apply)",
                shorten_home(path, home)
            )
        }
        config::Status::Defaults { path: None } => "none (built-in defaults apply)".to_owned(),
        config::Status::Invalid { path, .. } => shorten_home(path, home),
    }
}

/// Renders the read-only `doctor` report.
pub fn format_doctor(
    report: &Report,
    index_path: &Path,
    projects: usize,
    home: Option<&Path>,
    config_status: &config::Status,
    storage: &str,
) -> String {
    let mut out = String::new();
    let noun = plural(projects, "project", "projects");
    out.push_str(&format!(
        "index: {} ({projects} {noun})\n",
        shorten_home(index_path, home)
    ));
    out.push_str(&format!("storage: {storage}\n"));
    out.push_str(&format!(
        "config: {}\n",
        describe_config(config_status, home)
    ));

    if report.is_clean() {
        out.push_str(&format!("\n{}\n", role(Role::Good, "no problems found")));
        if projects == 0 {
            out.push_str("\nhint: `overdosecd add <path>` starts the index\n");
        }
        return out;
    }

    out.push_str(&format!("\nissues ({}):\n", report.issues.len()));
    let mut stale = false;
    for issue in &report.issues {
        match issue {
            Issue::StalePath { name, path, .. } => {
                stale = true;
                out.push_str(&format!(
                    "  - {} `{}` -> {} (directory no longer exists)\n",
                    role(Role::Bad, "stale:"),
                    sanitize::text(name),
                    shorten_home(path, home)
                ));
            }
            Issue::DuplicateName { name, count } => out.push_str(&format!(
                "  - {} `{}` is used by {count} projects; queries for it are ambiguous (`overdosecd rename`)\n",
                role(Role::Warn, "duplicate name:"),
                sanitize::text(name)
            )),
            Issue::QuarantineFile(path) => out.push_str(&format!(
                "  - {} {} (kept; review and delete manually)\n",
                role(Role::Dim, "quarantine:"),
                shorten_home(path, home)
            )),
            Issue::StrayFile(path) => out.push_str(&format!(
                "  - {} {} (no projects.db beside it; delete it if no overdosecd is running)\n",
                role(Role::Bad, "stray:"),
                shorten_home(path, home)
            )),
            Issue::LegacyJson { path } => out.push_str(&format!(
                "  - {} {} was not migrated (the database already holds projects); `overdosecd migrate` reports why\n",
                role(Role::Warn, "legacy:"),
                shorten_home(path, home)
            )),
            Issue::DeprecatedStorageKey => out.push_str(&format!(
                "  - {} the `[storage] backend` setting is ignored; SQLite is the only backend\n",
                role(Role::Dim, "config:")
            )),
            Issue::IndexPermissions { path, mode } => out.push_str(&format!(
                "  - {} {} is mode {mode:04o} (expected 0600)\n",
                role(Role::Bad, "permissions:"),
                shorten_home(path, home)
            )),
            Issue::CachePermissions { path, mode } => out.push_str(&format!(
                "  - {} {} is mode {mode:04o} (expected 0600)\n",
                role(Role::Bad, "permissions:"),
                shorten_home(path, home)
            )),
            Issue::VisitsPermissions { path, mode } => out.push_str(&format!(
                "  - {} {} is mode {mode:04o} (expected 0600)\n",
                role(Role::Bad, "permissions:"),
                shorten_home(path, home)
            )),
            Issue::SidecarPermissions { path, mode } => out.push_str(&format!(
                "  - {} {} is mode {mode:04o} (expected 0600)\n",
                role(Role::Bad, "permissions:"),
                shorten_home(path, home)
            )),
            Issue::RelativePath { name, path } => out.push_str(&format!(
                "  - {} `{}` -> {} (stored path must be absolute)\n",
                role(Role::Bad, "relative path:"),
                sanitize::text(name),
                shorten_home(path, home)
            )),
            Issue::InvalidEnvKey { project, key } => out.push_str(&format!(
                "  - {} project {} has invalid profile env key {} (must be a shell identifier)\n",
                role(Role::Bad, "profile:"),
                sanitize::quoted(project),
                sanitize::quoted(key)
            )),
            Issue::DataDirNotWritable(path) => out.push_str(&format!(
                "  - {} data directory {} is not writable\n",
                role(Role::Bad, "permissions:"),
                shorten_home(path, home)
            )),
            Issue::DataDirPermissions { path, mode } => out.push_str(&format!(
                "  - {} {} is mode {mode:04o} (expected 0700)\n",
                role(Role::Bad, "permissions:"),
                shorten_home(path, home)
            )),
            Issue::ControlInValue {
                project,
                field,
                value,
            } => out.push_str(&format!(
                "  - {} project {} has unsafe characters in its {field} (rename or repath it): {}\n",
                role(Role::Bad, "unsafe:"),
                sanitize::quoted(project),
                sanitize::quoted(value)
            )),
            Issue::ConfigProblem { path, message } => out.push_str(&format!(
                "  - {} {}: {}\n",
                role(Role::Bad, "config:"),
                shorten_home(path, home),
                sanitize::text(message)
            )),
            Issue::SymlinkedFile(path) => out.push_str(&format!(
                "  - {} {} is a symbolic link; overdosecd refuses it (move it aside and let overdosecd recreate it)\n",
                role(Role::Bad, "symlink:"),
                shorten_home(path, home)
            )),
        }
    }

    let mut hints: Vec<String> = Vec::new();
    if stale {
        hints.push("`--fix` repairs stale projects interactively".to_owned());
    }
    if projects > 0 {
        hints.push("`--refresh` updates stored metadata".to_owned());
    }
    if !hints.is_empty() {
        out.push_str(&format!(
            "\n{} {}\n",
            role(Role::Dim, "hint:"),
            hints.join("; ")
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matcher::Reason;
    use chrono::Duration;
    use std::path::PathBuf;

    fn no_color() {
        colored::control::set_override(false);
    }

    #[test]
    fn relative_time_buckets() {
        let now = Utc::now();
        assert_eq!(relative_time(now - Duration::seconds(30), now), "just now");
        assert_eq!(relative_time(now - Duration::minutes(5), now), "5m ago");
        assert_eq!(relative_time(now - Duration::hours(3), now), "3h ago");
        assert_eq!(relative_time(now - Duration::days(2), now), "2d ago");
        assert!(relative_time(now - Duration::days(45), now).starts_with("20"));
    }

    #[test]
    fn shorten_home_replaces_prefix() {
        let home = Path::new("/home/user");
        assert_eq!(
            shorten_home(Path::new("/home/user/code/x"), Some(home)),
            "~/code/x"
        );
        assert_eq!(shorten_home(Path::new("/home/user"), Some(home)), "~");
        assert_eq!(shorten_home(Path::new("/opt/x"), Some(home)), "/opt/x");
        assert_eq!(shorten_home(Path::new("/opt/x"), None), "/opt/x");
    }

    #[test]
    fn init_scripts_contain_wrapper_and_allowlist() {
        no_color();
        let zsh = init_script(Shell::Zsh, HookSettings::default());
        assert!(zsh.contains("ocd()"));
        assert!(zsh.contains("command overdosecd"));
        assert!(zsh.contains("|| return 1"));
        for command in [
            "add",
            "alias",
            "completions",
            "doctor",
            "goto",
            "list",
            "pin",
            "rename",
            "tag",
            "ui",
            "unpin",
        ] {
            assert!(
                zsh.contains(command),
                "allowlist should include `{command}`"
            );
        }

        let fish = init_script(Shell::Fish, HookSettings::default());
        assert!(fish.contains("function ocd"));
        assert!(fish.contains("add alias"));
    }

    #[test]
    fn wrappers_survive_dash_queries_and_a_failing_hook() {
        no_color();
        for shell in [Shell::Bash, Shell::Zsh] {
            let script = init_script(
                shell,
                HookSettings {
                    record: true,
                    enter: true,
                    ..HookSettings::default()
                },
            );
            assert!(script.contains("goto --confident ${track:+\"$track\"} -- \"$@\""));
            assert!(
                script
                    .contains("IFS=' '; command overdosecd ui ${track:+\"$track\"} --query=\"$*\"")
            );
            assert!(script.contains("goto ${track:+\"$track\"} -- \"$@\""));
            assert!(script.contains("builtin cd -- \"$target\" || return 1"));
            let word = if shell == Shell::Bash { "bash" } else { "zsh" };
            assert!(script.contains(&format!("enter {word} -- \"$target\"")));
            assert!(script.contains("complete -- \"$current\""));
            assert!(script.contains("builtin cd \"$@\" || return"));
            assert!(script.contains("command overdosecd hook || true\n  return 0"));
            assert!(
                script.contains("goto)")
                    && script.contains(r#"case "${1:-}" in"#)
                    && script.contains(
                        r#"target="$(command overdosecd goto ${track:+"$track"} -- "$@")""#
                    ),
                "{shell:?} must cd for `ocd goto <name>` and pass flags through"
            );
        }

        let fish = init_script(
            Shell::Fish,
            HookSettings {
                record: true,
                enter: true,
                ..HookSettings::default()
            },
        );
        assert!(fish.contains("goto --confident $track -- $argv"));
        assert!(fish.contains("string join ' ' -- $argv"));
        assert!(fish.contains("ui $track --query=\"$query\""));
        assert!(fish.contains("goto $track -- $argv"));
        assert!(fish.contains("builtin cd -- $target"));
        assert!(fish.contains("enter fish -- $target | source"));
        assert!(fish.contains("complete -- (commandline -ct)"));
        assert!(fish.contains("command overdosecd hook\n    return 0"));
    }

    #[test]
    fn wrappers_open_the_picker_for_bare_ocd_and_ui() {
        no_color();

        let zsh = init_script(Shell::Zsh, HookSettings::default());
        assert!(
            zsh.contains("command overdosecd ui"),
            "bare ocd must open the picker"
        );
        assert!(zsh.contains("ui|--ui)"), "--ui must alias ui");
        assert!(
            !zsh.contains("usage: ocd"),
            "bare ocd no longer prints usage"
        );

        let fish = init_script(Shell::Fish, HookSettings::default());
        assert!(fish.contains("case ui --ui"));
        assert!(fish.contains("command overdosecd ui $argv[2..-1]"));
    }

    #[test]
    fn wrappers_jump_confidently_and_fall_back_to_the_picker() {
        no_color();

        let zsh = init_script(Shell::Zsh, HookSettings::default());
        assert!(
            zsh.contains("command overdosecd goto --confident"),
            "the jump path asks for a confident match"
        );
        assert!(
            zsh.contains("command overdosecd ui ${track:+\"$track\"} --query"),
            "a miss falls back to the picker with the query"
        );
        assert!(
            zsh.contains("[ -t 0 ]"),
            "scripts keep plain goto and its messages"
        );
        assert!(zsh.contains("--cmd)"), "there is a terminal-command mode");
        assert!(zsh.contains("--cmd --no-track"), "completion offers --cmd");

        let fish = init_script(Shell::Fish, HookSettings::default());
        assert!(fish.contains("command overdosecd goto --confident"));
        assert!(fish.contains("isatty stdin"));
        assert!(fish.contains("case --cmd"));
        assert!(fish.contains("--cmd --no-track"));
    }

    #[test]
    fn init_scripts_install_the_hook_only_when_asked() {
        no_color();
        let jump = |shell| match shell {
            Shell::Fish => "builtin cd -- $target",
            _ => "builtin cd -- \"$target\"",
        };
        for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
            let plain = init_script(shell, HookSettings::default());
            assert!(
                plain.contains(jump(shell)),
                "{shell:?} jumps must use the builtin: {plain}"
            );
            assert!(
                !plain.contains("overdosecd hook"),
                "{shell:?} must not hook by default"
            );

            for hooks in [
                HookSettings {
                    record: true,
                    hint: false,
                    enter: false,
                },
                HookSettings {
                    record: false,
                    hint: true,
                    enter: false,
                },
            ] {
                let script = init_script(shell, hooks);
                assert!(script.contains("overdosecd hook"), "{shell:?}: {script}");
                let wrapper = match shell {
                    Shell::Fish => "builtin cd $argv",
                    _ => "builtin cd \"$@\"",
                };
                assert!(script.contains(wrapper), "{shell:?} wrapper: {script}");
            }

            // `[general] hooks` adds the enter step to every jump; the
            // default wrapper does not carry it at all.
            let with_enter = init_script(
                shell,
                HookSettings {
                    record: false,
                    hint: false,
                    enter: true,
                },
            );
            let word = match shell {
                Shell::Fish => "enter fish",
                Shell::Bash => "enter bash",
                Shell::Zsh => "enter zsh",
            };
            assert!(with_enter.contains(word), "{shell:?}: {with_enter}");
        }
        assert!(!HookSettings::default().any());
        assert!(
            HookSettings {
                record: false,
                hint: true,
                enter: false,
            }
            .any()
        );
    }

    #[test]
    fn completion_scripts_are_generated_for_every_shell() {
        no_color();
        for (shell, marker) in [
            (Shell::Bash, "_overdosecd"),
            (Shell::Zsh, "#compdef overdosecd"),
            (Shell::Fish, "complete -c overdosecd"),
        ] {
            let script = completion_script(shell);
            assert!(
                script.contains(marker),
                "{shell:?} script should contain {marker:?}:\n{script}"
            );
        }
    }

    #[test]
    fn allowlist_excludes_hidden_commands() {
        no_color();
        let zsh = init_script(Shell::Zsh, HookSettings::default());
        let case_line = zsh
            .lines()
            .find(|line| line.contains("--help|--version"))
            .expect("allowlist line");
        let tokens: Vec<&str> = case_line.split('|').collect();
        assert!(
            tokens.contains(&"completions"),
            "the public command is reserved: {case_line}"
        );
        assert!(
            !tokens.contains(&"complete"),
            "the hidden helper must stay usable as a project name: {case_line}"
        );
    }

    #[test]
    fn init_scripts_register_ocd_completion() {
        no_color();

        let bash = init_script(Shell::Bash, HookSettings::default());
        assert!(bash.contains("_ocd()"));
        assert!(bash.contains("complete -F _ocd ocd"));
        assert!(bash.contains("command overdosecd complete"));

        let zsh = init_script(Shell::Zsh, HookSettings::default());
        assert!(zsh.contains("compadd -a candidates"));
        assert!(zsh.contains("$+functions[compdef]"));
        assert!(zsh.contains("compdef _ocd ocd"));

        let fish = init_script(Shell::Fish, HookSettings::default());
        assert!(fish.contains("complete -c ocd"));
        assert!(fish.contains("command overdosecd complete"));
    }

    #[test]
    fn init_scripts_handle_previous_project_dash_and_bash_colon_completion() {
        no_color();
        for shell in [Shell::Bash, Shell::Zsh] {
            let plain = init_script(shell, HookSettings::default());
            assert!(
                plain.contains(r#"if [ "$#" -eq 1 ] && [ "$1" = "-" ]; then"#),
                "{shell:?} missing dash branch:\n{plain}"
            );
            assert!(
                plain.contains(r#"target="$(command overdosecd goto ${track:+"$track"} -- -)""#),
                "{shell:?} missing goto - call:\n{plain}"
            );
            let with_enter = init_script(
                shell,
                HookSettings {
                    record: false,
                    hint: false,
                    enter: true,
                },
            );
            assert_eq!(
                with_enter.matches("command overdosecd enter").count(),
                9,
                "{shell:?} should attach enter to every jump branch"
            );
        }

        let fish_plain = init_script(Shell::Fish, HookSettings::default());
        assert!(
            fish_plain.contains(r#"if test (count $argv) -eq 1; and test "$argv[1]" = "-""#),
            "fish missing dash branch:\n{fish_plain}"
        );
        assert!(
            fish_plain.contains("command overdosecd goto $track -- -"),
            "fish missing goto - call:\n{fish_plain}"
        );
        let fish_enter = init_script(
            Shell::Fish,
            HookSettings {
                record: false,
                hint: false,
                enter: true,
            },
        );
        assert_eq!(
            fish_enter.matches("command overdosecd enter fish").count(),
            11,
            "fish should attach enter to every jump branch (goto has flag/plain branches)"
        );

        let bash = init_script(Shell::Bash, HookSettings::default());
        assert!(bash.contains(r#"line_prefix="${COMP_LINE:0:COMP_POINT}""#));
        assert!(bash.contains(r#"printf -v quoted '%q' "${candidate#"${repo}:"}""#));
        assert!(bash.contains(r#"printf -v quoted '%q' "$candidate""#));
    }

    #[test]
    fn format_projects_marks_pinned_and_missing() {
        no_color();
        let dir = tempfile::tempdir().expect("tempdir");
        let mut pinned = Project::for_test("alpha", dir.path().to_str().expect("utf-8 temp path"));
        pinned.pinned = true;
        let missing = Project::for_test("beta", "/tmp/overdosecd-does-not-exist-beta");

        let table = format_projects(&[pinned, missing], None, None);
        assert!(table.contains("★ alpha"), "table was:\n{table}");
        assert!(table.contains("! beta"), "table was:\n{table}");
        assert!(table.contains("NAME"));
        assert!(table.contains("LAST USED"));
        assert!(table.contains("! = directory missing"));
    }

    #[test]
    fn format_debug_lists_candidates_with_scores() {
        no_color();
        let matches = vec![
            Match::for_test("app-one", "/code/app-one", 2_000, Reason::NamePrefix),
            Match::for_test("app-two", "/code/app-two", 1_950, Reason::NamePrefix),
        ];

        let rendered = format_debug("app", &matches, None);
        assert!(
            rendered.contains("debug: 2 candidates for `app`"),
            "rendered:\n{rendered}"
        );
        assert!(rendered.contains("  1. app-one -> /code/app-one (name prefix, score 2000)"));
        assert!(rendered.contains("  2. app-two -> /code/app-two (name prefix, score 1950)"));
        assert_eq!(rendered.lines().count(), 3);

        assert_eq!(
            format_debug("qqq", &[], None),
            "debug: no candidates for `qqq`\n"
        );
        assert!(
            format_debug("app-one", &matches[..1], None)
                .contains("debug: 1 candidate for `app-one`")
        );
    }

    #[test]
    fn parse_width_accepts_positive_numbers_only() {
        assert_eq!(parse_width(Some("100")), Some(100));
        assert_eq!(parse_width(Some(" 80 ")), Some(80));
        assert_eq!(parse_width(Some("0")), None);
        assert_eq!(parse_width(Some("wide")), None);
        assert_eq!(parse_width(None), None);
    }

    #[test]
    fn info_line_aligns_values() {
        no_color();
        assert_eq!(info_line("name:", "alpha"), "name:      alpha");
        assert_eq!(info_line("last used:", "never"), "last used: never");
    }

    #[test]
    fn format_doctor_reports_issues_and_hints() {
        no_color();
        let report = Report {
            issues: vec![
                Issue::StalePath {
                    id: "gone-id".to_owned(),
                    name: "gone".to_owned(),
                    path: PathBuf::from("/tmp/gone"),
                },
                Issue::QuarantineFile(PathBuf::from("/data/projects.json.corrupt-1")),
            ],
        };
        let rendered = format_doctor(
            &report,
            Path::new("/data/projects.db"),
            2,
            None,
            &config::Status::Defaults { path: None },
            "sqlite (schema v2)",
        );
        assert!(rendered.contains("index: /data/projects.db (2 projects)"));
        assert!(rendered.contains("issues (2):"));
        assert!(rendered.contains("stale: `gone` -> /tmp/gone"));
        assert!(rendered.contains("quarantine: /data/projects.json.corrupt-1"));
        assert!(rendered.contains("`--fix` repairs stale projects"));
        assert!(rendered.contains("`--refresh` updates stored metadata"));
    }

    #[test]
    fn format_doctor_reports_a_clean_index() {
        no_color();
        let rendered = format_doctor(
            &Report::default(),
            Path::new("/data/projects.json"),
            1,
            None,
            &config::Status::Defaults { path: None },
            "json",
        );
        assert!(rendered.contains("1 project)"));
        assert!(rendered.contains("storage: json"));
        assert!(rendered.contains("no problems found"));
        assert!(!rendered.contains("--fix"));
    }

    #[test]
    fn format_doctor_describes_the_config_file() {
        no_color();

        let missing = format_doctor(
            &Report::default(),
            Path::new("/data/projects.json"),
            0,
            None,
            &config::Status::Defaults {
                path: Some(PathBuf::from("/home/user/.config/overdosecd/config.toml")),
            },
            "json",
        );
        assert!(
            missing.contains("config: /home/user/.config/overdosecd/config.toml (not found; built-in defaults apply)"),
            "rendered:\n{missing}"
        );

        let loaded = format_doctor(
            &Report::default(),
            Path::new("/data/projects.json"),
            0,
            Some(Path::new("/home/user")),
            &config::Status::Loaded {
                path: PathBuf::from("/home/user/.config/overdosecd/config.toml"),
            },
            "json",
        );
        assert!(
            loaded.contains("config: ~/.config/overdosecd/config.toml\n"),
            "rendered:\n{loaded}"
        );

        let broken = format_doctor(
            &Report {
                issues: vec![Issue::ConfigProblem {
                    path: PathBuf::from("/home/user/.config/overdosecd/config.toml"),
                    message: "unknown field `frquency_max`".to_owned(),
                }],
            },
            Path::new("/data/projects.json"),
            0,
            Some(Path::new("/home/user")),
            &config::Status::Invalid {
                path: PathBuf::from("/home/user/.config/overdosecd/config.toml"),
                message: "unknown field `frquency_max`".to_owned(),
            },
            "json",
        );
        assert!(
            broken.contains(
                "  - config: ~/.config/overdosecd/config.toml: unknown field `frquency_max`"
            ),
            "rendered:\n{broken}"
        );
    }

    #[test]
    fn format_projects_only_shows_used_columns() {
        no_color();
        let plain = Project::for_test("alpha", "/tmp/overdosecd-does-not-exist-alpha");
        let table = format_projects(&[plain], None, None);
        assert!(!table.contains("ALIASES"));
        assert!(!table.contains("TAGS"));
    }

    /// Column of `needle` within `line`, measured in terminal cells.
    fn column_of(line: &str, needle: &str) -> usize {
        let byte = line.find(needle).expect("needle in line");
        UnicodeWidthStr::width(&line[..byte])
    }

    #[test]
    fn format_projects_aligns_wide_characters() {
        no_color();
        let dir = tempfile::tempdir().expect("tempdir");
        let cjk = dir.path().join("日本語");
        let ascii = dir.path().join("alpha");
        std::fs::create_dir(&cjk).expect("create cjk dir");
        std::fs::create_dir(&ascii).expect("create ascii dir");

        let cjk_project = Project::for_test("日本語", cjk.to_str().expect("utf-8 path"));
        let ascii_project = Project::for_test("alpha", ascii.to_str().expect("utf-8 path"));
        let table = format_projects(&[cjk_project, ascii_project], None, None);

        let lines: Vec<&str> = table.lines().collect();
        let path_column = column_of(lines[0], "PATH");
        assert_eq!(column_of(lines[1], cjk.to_str().unwrap()), path_column);
        assert_eq!(column_of(lines[2], ascii.to_str().unwrap()), path_column);
        assert_eq!(column_of(lines[0], "NAME"), 0);
    }

    #[test]
    fn format_projects_without_width_keeps_full_paths() {
        no_color();
        let long = "/tmp/overdosecd-does-not-exist-very-long-project-directory-name";
        let table = format_projects(&[Project::for_test("long", long)], None, None);
        assert!(table.contains(long), "table was:\n{table}");
        assert!(!table.contains('…'));
    }

    #[test]
    fn format_projects_truncates_to_the_given_width() {
        no_color();
        let long = "/tmp/overdosecd-does-not-exist-very-long-project-directory-name";
        let table = format_projects(&[Project::for_test("long", long)], None, Some(40));
        for line in table.lines() {
            assert!(
                display_width(line) <= 40,
                "line wider than 40 cells: {line:?}"
            );
        }
        assert!(table.contains('…'), "table was:\n{table}");
        assert!(
            table.contains("name"),
            "the final path component should survive: \n{table}"
        );
    }

    #[test]
    fn format_projects_fits_a_narrow_terminal_with_all_columns() {
        no_color();
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().to_str().expect("utf-8 temp path");
        let mut alpha = Project::for_test("alpha", path);
        alpha.aliases.push("first".into());
        alpha.tags.push("rust".into());
        let mut bravo = Project::for_test("bravado", path);
        bravo.aliases.push("second".into());
        bravo.tags.push("cli".into());

        let table = format_projects(&[alpha, bravo], None, Some(40));
        for line in table.lines() {
            assert!(
                display_width(line) <= 40,
                "line wider than 40 cells: {line:?}"
            );
        }
    }

    #[test]
    fn truncate_to_elides_the_middle() {
        assert_eq!(truncate_to("short", 10), "short");
        assert_eq!(truncate_to("anything", 0), "");
        assert_eq!(truncate_to("anything", 1), "…");

        let cut = truncate_to("a-very-long-project-name", 12);
        assert!(display_width(&cut) <= 12);
        assert!(cut.contains('…'));
        assert!(cut.starts_with("a-v"));
        assert!(cut.ends_with("ame"), "cut was {cut:?}");
    }

    #[test]
    fn truncation_counts_wide_characters() {
        let text = "日本語日本語日本語"; // 24 cells
        let cut = truncate_to(text, 11);
        assert!(display_width(&cut) <= 11, "cut was {cut:?}");
        assert!(cut.contains('…'));

        let head = take_prefix(text, 5);
        assert_eq!(head, "日本");
        let tail = take_suffix(text, 7);
        assert_eq!(tail, "日本語");
    }

    #[test]
    fn truncate_path_keeps_the_final_component() {
        let full = "/home/user/code/overdosecd";
        assert_eq!(truncate_path(full, 30), full);

        let cut = truncate_path("/home/user/code/projects/overdosecd", 20);
        assert!(display_width(&cut) <= 20);
        assert!(cut.ends_with("/overdosecd"), "cut was {cut:?}");
        assert!(cut.starts_with("/home…"), "cut was {cut:?}");

        // A final component with no room for a head still survives.
        let cut = truncate_path("/a/b/a-component-that-is-long", 14);
        assert!(display_width(&cut) <= 14);
        assert!(cut.contains('…'), "cut was {cut:?}");
    }

    #[test]
    fn shrink_to_budget_respects_floors_before_giving_up() {
        let mut widths = vec![10, 40, 10];
        let floors = vec![6, 12, usize::MAX];
        shrink_to_budget(&mut widths, &floors, &[1, 0, 2], 40);
        assert_eq!(
            widths,
            vec![10, 16, 10],
            "the path gives up space first, and LAST USED never shrinks"
        );
    }

    #[test]
    fn a_tiny_budget_never_renders_a_wider_row() {
        no_color();
        let projects = vec![
            Project::for_test("alpha", "/home/user/alpha"),
            Project::for_test("beta", "/home/user/beta"),
        ];
        let missing = vec![false, false];
        for budget in 1..12 {
            let rendered = format_projects_with_missing(&projects, &missing, None, Some(budget));
            for line in rendered.lines() {
                assert!(
                    display_width(line) <= budget,
                    "budget {budget} overflowed: {line:?}"
                );
            }
        }

        // The `! = directory missing` legend is a line too and must respect
        // the same budget (the no-missing case above cannot catch it).
        let missing = vec![false, true];
        for budget in 1..12 {
            let rendered = format_projects_with_missing(&projects, &missing, None, Some(budget));
            for line in rendered.lines() {
                assert!(
                    display_width(line) <= budget,
                    "budget {budget} overflowed with the legend: {line:?}"
                );
            }
        }
    }

    #[test]
    fn the_output_funnel_refuses_foreign_sequences() {
        assert!(print_line("plain").is_ok());
        // Colour changes are the only escapes overdosecd itself emits.
        assert!(print_line("\u{1b}[31mred\u{1b}[0m").is_ok());
        for bad in [
            "title\u{1b}]0;pwned\u{7}",
            "hyperlink\u{1b}]8;;http://evil.example\u{1b}\\",
            "clear\u{1b}[2J",
            "bell\u{7}",
            // A leaked newline would break goto's one-path-per-line contract.
            "two\nlines",
            "carriage\rreturn",
            "tab\there",
            "del\u{7f}",
            "c1\u{9b}",
            "bidi\u{202e}",
            "conceal\u{1b}[8m",
        ] {
            assert!(
                matches!(print_line(bad), Err(Error::UnsafeOutput)),
                "the funnel must refuse {bad:?}"
            );
        }
        // The raw writers accept the multi-line documents they exist for,
        // but not a stray carriage return or tab.
        assert!(guard("line one\nline two", true).is_ok());
        assert!(guard("line one\rline two", true).is_err());
    }

    #[test]
    fn the_sgr_whitelist_covers_what_the_theme_emits() {
        // What `colored` produces from the theme's roles.
        for fine in [
            "\u{1b}[31mred\u{1b}[0m",
            "\u{1b}[1;38;5;196mbold",
            "\u{1b}[38;2;1;2;3mtruecolor\u{1b}[0m",
            "\u{1b}[22mnormal",
            "\u{1b}[m",
        ] {
            assert!(guard(fine, false).is_ok(), "{fine:?} must pass");
        }
        // Well-formed SGR that hides or inverts text is still foreign.
        for bad in [
            "\u{1b}[8mconceal",
            "\u{1b}[5mblink",
            "\u{1b}[6mblink",
            "\u{1b}[7mreverse",
            "\u{1b}[4munderline",
            "\u{1b}[9mstrike",
            "\u{1b}[53moverline",
            // Malformed or out-of-range channels.
            "\u{1b}[38;5;300m",
            "\u{1b}[38;2;1;2m",
            "\u{1b}[38;7;1m",
            "\u{1b}[;;m",
        ] {
            assert!(guard(bad, false).is_err(), "{bad:?} must be refused");
        }
    }

    #[test]
    fn print_jump_path_refuses_relative_non_utf8_and_dangerous_paths() {
        assert!(matches!(
            print_jump_path(Path::new("..")),
            Err(Error::RelativePath { .. })
        ));
        assert!(matches!(
            print_jump_path(Path::new("-")),
            Err(Error::RelativePath { .. })
        ));
        assert!(matches!(
            print_jump_path(Path::new("/tmp/bad\u{1b}[31m")),
            Err(Error::UnsafePath(_))
        ));
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let raw = Path::new(OsStr::from_bytes(b"/tmp/\xff"));
            assert!(matches!(print_jump_path(raw), Err(Error::NonUtf8Path(_))));
        }
    }

    #[test]
    fn format_doctor_renders_relative_visits_and_invalid_env_key_issues() {
        no_color();
        let report = Report {
            issues: vec![
                Issue::RelativePath {
                    name: "rel".to_owned(),
                    path: PathBuf::from(".."),
                },
                Issue::VisitsPermissions {
                    path: PathBuf::from("/data/hook-visits.lock"),
                    mode: 0o644,
                },
                Issue::InvalidEnvKey {
                    project: "app".to_owned(),
                    key: "BAD NAME".to_owned(),
                },
            ],
        };
        let rendered = format_doctor(
            &report,
            Path::new("/data/projects.db"),
            1,
            None,
            &config::Status::Defaults { path: None },
            "sqlite (schema v3)",
        );
        assert!(
            rendered.contains("relative path: `rel` -> .."),
            "{rendered}"
        );
        assert!(
            rendered.contains("permissions: /data/hook-visits.lock is mode 0644"),
            "{rendered}"
        );
        assert!(
            rendered.contains("invalid profile env key \"BAD NAME\""),
            "{rendered}"
        );
    }
}
