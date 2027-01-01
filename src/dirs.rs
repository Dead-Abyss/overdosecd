//! Platform directory resolution, hand-rolled so the unmaintained
//! `directories` crate is not needed.
//!
//! Linux only: `$XDG_DATA_HOME` or `~/.local/share`, and `$XDG_CONFIG_HOME`
//! or `~/.config`. A relative `XDG_*` value is ignored, as the XDG spec
//! requires.
//!
//! The `XDG_*` variables win over `$HOME`, so a minimal environment that sets
//! them explicitly works without a home directory. Only the fallback needs
//! `$HOME`.
//!
//! Recorded trade-off: an unset `HOME` (with no overriding `XDG_*` value)
//! errors instead of resolving through `getpwuid`, so the caller gets `None`
//! and reports a clear error rather than a silently resolved home.

use std::ffi::OsString;
use std::path::PathBuf;

/// The application segment of every overdosecd path.
const APP: &str = "overdosecd";

/// The per-application data directory (`projects.db` lives here).
pub fn data_dir() -> Option<PathBuf> {
    data_dir_with(os_env)
}

fn data_dir_with(lookup: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    absolute_env_with(&lookup, "XDG_DATA_HOME")
        .map(|base| base.join(APP))
        .or_else(|| home_dir_with(&lookup).map(|home| home.join(".local/share").join(APP)))
}

/// The overdosecd config directory (`~/.config/overdosecd`).
pub fn config_dir() -> Option<PathBuf> {
    config_dir_with(os_env)
}

fn config_dir_with(lookup: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    absolute_env_with(&lookup, "XDG_CONFIG_HOME")
        .map(|base| base.join(APP))
        .or_else(|| home_dir_with(&lookup).map(|home| home.join(".config").join(APP)))
}

/// The base local data directory used by third-party tools such as zoxide.
pub fn data_local_dir() -> Option<PathBuf> {
    data_local_dir_with(os_env)
}

fn data_local_dir_with(lookup: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    absolute_env_with(&lookup, "XDG_DATA_HOME")
        .or_else(|| home_dir_with(&lookup).map(|home| home.join(".local/share")))
}

/// The user's home directory: `$HOME`.
///
/// A relative `$HOME` is refused for the same reason a relative `XDG_*` value
/// is ignored: every store path is built from it, and a relative home would
/// silently resolve against whatever directory the shell happens to be in.
pub fn home_dir() -> Option<PathBuf> {
    home_dir_with(os_env)
}

/// Testable [`home_dir`] with an injected lookup.
fn home_dir_with(lookup: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    lookup("HOME")
        .map(PathBuf::from)
        .filter(|value| value.is_absolute())
}

/// A non-empty environment value.
pub(crate) fn os_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

/// A non-empty environment value that is an absolute path; relative XDG
/// values are ignored per the specification.
fn absolute_env_with(lookup: &impl Fn(&str) -> Option<OsString>, name: &str) -> Option<PathBuf> {
    lookup(name)
        .map(PathBuf::from)
        .filter(|value| value.is_absolute())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(key, value)| (key.to_string(), OsString::from(value)))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn home_dir_reads_the_home_variable() {
        // The test process always has a `HOME`; the value is whatever the
        // sandbox set, so assert the shape rather than a literal.
        let home = home_dir().expect("a home directory");
        assert!(home.is_absolute(), "home must be absolute: {home:?}");
    }

    #[test]
    fn relative_xdg_values_are_ignored() {
        assert_eq!(
            absolute_env_with(&env(&[]), "OVERDOSECD_TEST_UNSET_VARIABLE"),
            None
        );
        assert_eq!(absolute_env_with(&env(&[("X", "relative/dir")]), "X"), None);
        assert_eq!(
            absolute_env_with(&env(&[("X", "/abs/dir")]), "X"),
            Some(PathBuf::from("/abs/dir"))
        );
        assert_eq!(absolute_env_with(&env(&[("X", "")]), "X"), None);
    }

    #[test]
    fn relative_home_is_refused() {
        assert_eq!(home_dir_with(|_| Some("relative/home".into())), None);
        assert_eq!(home_dir_with(|_| Some(String::new().into())), None);
        assert_eq!(home_dir_with(|_| None), None);
        assert_eq!(
            home_dir_with(|_| Some("/home/user".into())),
            Some(PathBuf::from("/home/user"))
        );
    }

    #[test]
    fn layout_matches_the_documented_paths() {
        let home_only = env(&[("HOME", "/home/user")]);
        assert_eq!(
            data_dir_with(&home_only),
            Some(PathBuf::from("/home/user/.local/share/overdosecd"))
        );
        assert_eq!(
            config_dir_with(&home_only),
            Some(PathBuf::from("/home/user/.config/overdosecd"))
        );
        assert_eq!(
            data_local_dir_with(&home_only),
            Some(PathBuf::from("/home/user/.local/share"))
        );

        let with_xdg = env(&[
            ("HOME", "/home/user"),
            ("XDG_DATA_HOME", "/xdg/data"),
            ("XDG_CONFIG_HOME", "/xdg/config"),
        ]);
        assert_eq!(
            data_dir_with(&with_xdg),
            Some(PathBuf::from("/xdg/data/overdosecd"))
        );
        assert_eq!(
            config_dir_with(&with_xdg),
            Some(PathBuf::from("/xdg/config/overdosecd"))
        );
        assert_eq!(
            data_local_dir_with(&with_xdg),
            Some(PathBuf::from("/xdg/data"))
        );
    }

    #[test]
    fn xdg_variables_work_without_home() {
        let xdg_only = env(&[
            ("XDG_DATA_HOME", "/xdg/data"),
            ("XDG_CONFIG_HOME", "/xdg/config"),
        ]);
        assert_eq!(
            data_dir_with(&xdg_only),
            Some(PathBuf::from("/xdg/data/overdosecd"))
        );
        assert_eq!(
            config_dir_with(&xdg_only),
            Some(PathBuf::from("/xdg/config/overdosecd"))
        );
        assert_eq!(
            data_local_dir_with(&xdg_only),
            Some(PathBuf::from("/xdg/data"))
        );
        // A relative XDG value is ignored: the HOME fallback decides.
        let bogus = env(&[("HOME", "/home/user"), ("XDG_DATA_HOME", "rel")]);
        assert_eq!(
            data_dir_with(&bogus),
            Some(PathBuf::from("/home/user/.local/share/overdosecd"))
        );
        // Without HOME either, there is no data directory.
        assert_eq!(data_dir_with(env(&[])), None);
        assert_eq!(config_dir_with(env(&[])), None);
    }
}
