//! The Git LFS filter in git's system config, which `aule init` sets for
//! pools whose jobs use Git LFS.
//!
//! It is what `git lfs install --system` writes, set with `git config`
//! instead: Homebrew's git-lfs belongs to the admin, and root runs no
//! binary that anyone but root could change. For the same reason a git
//! that isn't root's alone (Homebrew's, whose system config is in the
//! admin's own prefix) is run as the user who ran sudo, never as root.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::config::DEFAULT_PATH;

/// What the filter needs, as `git lfs install` writes it.
const FILTER: [(&str, &str); 4] = [
    ("filter.lfs.clean", "git-lfs clean -- %f"),
    ("filter.lfs.smudge", "git-lfs smudge -- %f"),
    ("filter.lfs.process", "git-lfs filter-process"),
    ("filter.lfs.required", "true"),
];

/// How to set the filter: with which git, and as whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    pub git: PathBuf,
    /// The user to run git as; `None` for root.
    pub as_user: Option<String>,
}

/// The state of the filter for the git that jobs find on the default PATH.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// git-lfs isn't installed.
    NoGitLfs,
    /// git isn't installed.
    NoGit,
    /// The system config has the filter.
    Set,
    /// It doesn't, and this would set it.
    Missing(Fix),
    /// It can't be read or set from here, and why.
    CantSet(String),
}

/// Looks at this machine.
#[must_use]
pub fn state() -> State {
    if which("git-lfs").is_none() {
        return State::NoGitLfs;
    }
    let Some(git) = which("git").and_then(|g| std::fs::canonicalize(g).ok()) else {
        return State::NoGit;
    };
    let as_user = match crate::service::not_root_only(&git) {
        None => None,
        Some(why) => match sudo_user() {
            Some(user) => Some(user),
            None => {
                return State::CantSet(format!(
                    "{why}, so root doesn't run it, and aule init wasn't started with sudo \
                     by a user it could run it as"
                ));
            }
        },
    };
    let fix = Fix { git, as_user };
    match has_filter(&fix, &[]) {
        Ok(true) => State::Set,
        Ok(false) => State::Missing(fix),
        Err(e) => State::CantSet(e.to_string()),
    }
}

/// Sets the filter in git's system config and checks that it took.
pub fn set(fix: &Fix) -> std::io::Result<()> {
    set_with(fix, &[])
}

fn set_with(fix: &Fix, extra_env: &[(&str, &str)]) -> std::io::Result<()> {
    for (key, value) in FILTER {
        let out = git(fix, extra_env)?
            .args(["config", "--system", key, value])
            .output()?;
        if !out.status.success() {
            return Err(std::io::Error::other(format!(
                "{} config --system {key} failed: {}",
                fix.git.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
    }
    if has_filter(fix, extra_env)? {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{} still reports no LFS filter in its system config",
            fix.git.display()
        )))
    }
}

/// Whether git's system config has `filter.lfs.process`.
fn has_filter(fix: &Fix, extra_env: &[(&str, &str)]) -> std::io::Result<bool> {
    let out = git(fix, extra_env)?
        .args(["config", "--system", "--get", "filter.lfs.process"])
        .output()?;
    match out.status.code() {
        Some(0) => Ok(!out.stdout.iter().all(u8::is_ascii_whitespace)),
        // Unset, or no system config file at all.
        Some(1) => Ok(false),
        _ => {
            let err = String::from_utf8_lossy(&out.stderr);
            // git 2.x says this, with status 128, when the file doesn't exist.
            if err.contains("unable to read config file") && err.contains("No such file") {
                return Ok(false);
            }
            Err(std::io::Error::other(format!(
                "{} config --system failed: {}",
                fix.git.display(),
                err.trim()
            )))
        }
    }
}

/// git with a cleared environment: the default PATH, and the user's own
/// HOME, USER and LOGNAME. As `fix.as_user`, it gets that user's uid and
/// gid from the password database and no supplementary groups.
fn git(fix: &Fix, extra_env: &[(&str, &str)]) -> std::io::Result<Command> {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new(&fix.git);
    cmd.env_clear()
        .env("PATH", DEFAULT_PATH)
        .envs(extra_env.iter().copied())
        .current_dir("/")
        .stdin(Stdio::null());
    if let Some(name) = &fix.as_user {
        let user = nix::unistd::User::from_name(name)
            .map_err(std::io::Error::from)?
            .ok_or_else(|| std::io::Error::other(format!("no user named {name}")))?;
        cmd.uid(user.uid.as_raw())
            .gid(user.gid.as_raw())
            .env("HOME", &user.dir)
            .env("USER", name)
            .env("LOGNAME", name);
    } else {
        cmd.env("HOME", "/var/empty")
            .env("USER", "root")
            .env("LOGNAME", "root");
    }
    Ok(cmd)
}

/// The user who ran sudo, if init runs under sudo and that user isn't root.
fn sudo_user() -> Option<String> {
    let name = std::env::var("SUDO_USER").ok()?;
    let user = nix::unistd::User::from_name(&name).ok()??;
    (!user.uid.is_root()).then_some(name)
}

/// `tool` on the default PATH.
fn which(tool: &str) -> Option<PathBuf> {
    DEFAULT_PATH
        .split(':')
        .map(|dir| Path::new(dir).join(tool))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_filter_is_written_to_git_s_system_config_and_read_back() {
        // With this machine's git, pointed at a system config of its own.
        let Some(git) = which("git") else {
            eprintln!("no git on the default PATH: skipped");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gitconfig");
        let env = [("GIT_CONFIG_SYSTEM", config.to_str().unwrap())];
        let fix = Fix { git, as_user: None };
        assert!(!has_filter(&fix, &env).unwrap(), "no file yet");

        set_with(&fix, &env).unwrap();
        assert!(has_filter(&fix, &env).unwrap());
        let text = std::fs::read_to_string(&config).unwrap();
        for value in [
            "clean = git-lfs clean -- %f",
            "smudge = git-lfs smudge -- %f",
            "process = git-lfs filter-process",
            "required = true",
        ] {
            assert!(text.contains(value), "{value}: {text}");
        }
        // Setting it again changes nothing.
        set_with(&fix, &env).unwrap();
        assert_eq!(std::fs::read_to_string(&config).unwrap(), text);

        // A config git can't write to is an error that names the key.
        let nowhere = dir.path().join("missing/gitconfig");
        let env = [("GIT_CONFIG_SYSTEM", nowhere.to_str().unwrap())];
        let err = set_with(&fix, &env).unwrap_err();
        assert!(err.to_string().contains("filter.lfs.clean"), "{err}");
    }
}
