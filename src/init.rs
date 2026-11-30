//! `aule init` (SPEC §6): a terminal wizard that adds a pool of runners to
//! this machine. It checks every answer against GitHub as it goes, shows
//! exactly what it will change, and only then writes anything.
//!
//! Prompts and host actions (users, the service) sit behind [`Prompt`] and
//! [`Host`], so the whole wizard runs in tests with scripted answers.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::config::{self, Config, JobUser};
use crate::doctor::{self, Status};
use crate::github::{self, Client, RunnerGroup, Scope, TokenKind};
use crate::secret::Secret;

/// How the wizard asks questions.
pub trait Prompt {
    /// Index of the chosen item.
    fn select(&mut self, prompt: &str, items: &[String], default: usize) -> std::io::Result<usize>;
    fn input(&mut self, prompt: &str, default: &str) -> std::io::Result<String>;
    /// Hidden input, for tokens.
    fn secret(&mut self, prompt: &str) -> std::io::Result<String>;
    fn confirm(&mut self, prompt: &str, default: bool) -> std::io::Result<bool>;
    fn say(&mut self, line: &str);
    /// Whether someone is there to answer: a question can then stand in
    /// for an error. `false` for input from a pipe or a script.
    fn interactive(&self) -> bool {
        false
    }
}

/// The real terminal.
pub struct Terminal;

impl Prompt for Terminal {
    fn select(&mut self, prompt: &str, items: &[String], default: usize) -> std::io::Result<usize> {
        dialoguer::Select::new()
            .with_prompt(prompt)
            .items(items)
            .default(default)
            .interact()
            .map_err(io_err)
    }
    fn input(&mut self, prompt: &str, default: &str) -> std::io::Result<String> {
        let mut i = dialoguer::Input::<String>::new()
            .with_prompt(prompt)
            .allow_empty(true);
        if !default.is_empty() {
            i = i.default(default.to_owned());
        }
        i.interact_text().map_err(io_err)
    }
    fn secret(&mut self, prompt: &str) -> std::io::Result<String> {
        dialoguer::Password::new()
            .with_prompt(prompt)
            .allow_empty_password(true)
            .interact()
            .map_err(io_err)
    }
    fn confirm(&mut self, prompt: &str, default: bool) -> std::io::Result<bool> {
        dialoguer::Confirm::new()
            .with_prompt(prompt)
            .default(default)
            .interact()
            .map_err(io_err)
    }
    fn say(&mut self, line: &str) {
        println!("{line}");
    }
    fn interactive(&self) -> bool {
        // What dialoguer goes by: it draws on stderr and reads keys from
        // the terminal itself, not from stdin.
        use std::io::IsTerminal;
        std::io::stderr().is_terminal()
    }
}

fn io_err(e: dialoguer::Error) -> std::io::Error {
    match e {
        dialoguer::Error::IO(e) => e,
    }
}

/// The aulë service's state.
pub use crate::service::State as Service;

/// What the wizard needs from the machine.
pub trait Host {
    fn is_root(&self) -> bool;
    fn user(&self, name: &str) -> Option<JobUser>;
    /// What `aule doctor` checks the new pool against.
    fn doctor_env(&self) -> &dyn doctor::Env;
    /// Whether `user` is root or in a group that grants root.
    fn privileged(&self, user: &JobUser) -> Option<String>;
    fn create_user(&self, name: &str) -> std::io::Result<()>;
    fn docker_available(&self) -> bool;
    fn cpus(&self) -> u32;
    fn service(&self) -> Service;
    /// Where the service would run aulë from, and why someone other than
    /// root could change that binary, if they could.
    fn service_binary(&self) -> std::io::Result<(PathBuf, Option<String>)>;
    /// Writes the service definition for the binary at `exe`.
    fn install_service(&self, exe: &Path) -> std::io::Result<()>;
    /// Where the root-owned copy goes (`service::ROOT_COPY`).
    fn copy_path(&self) -> PathBuf {
        PathBuf::from(crate::service::ROOT_COPY)
    }
    /// Whether the root-owned copy is already this binary.
    fn copy_is_current(&self) -> bool;
    /// Why a copy there would be no safer (its folder isn't root's alone).
    fn copy_blocked(&self) -> Option<String>;
    /// The Git LFS filter for the git that jobs find on the default PATH.
    fn lfs_state(&self) -> crate::lfs::State;
    /// Sets that filter in git's system config.
    fn set_lfs_filter(&self, fix: &crate::lfs::Fix) -> std::io::Result<()>;
    /// Whether the service manager still holds an older definition than
    /// the one on disk (launchd, after a change that wasn't reloaded).
    fn definition_not_loaded(&self) -> bool;
    /// Whether the running service was started before its binary was last
    /// replaced, so it still runs the old one.
    fn runs_old_binary(&self) -> bool;
    /// Points the installed service at `to` in place of `from`, keeping a
    /// copy of the old definition in `backup_dir`; returns that copy's path.
    fn repoint_service(
        &self,
        from: &Path,
        to: &Path,
        backup_dir: &Path,
    ) -> std::io::Result<Option<PathBuf>>;
    /// Starts the service on a definition that was just changed, waiting
    /// for running jobs first. `active`: it is running now.
    fn reload_service(&self, active: bool) -> std::io::Result<()>;
    /// Installs this binary as the root-owned copy and returns its path.
    fn install_copy(&self) -> std::io::Result<PathBuf>;
    /// Enables and starts aulë, or restarts it if it's running.
    fn start_service(&self, restart: bool) -> std::io::Result<()>;
}

/// This machine.
pub struct System;

const PRIVILEGED: &[&str] = &["sudo", "admin", "wheel", "docker", "adm", "root"];

impl Host for System {
    fn is_root(&self) -> bool {
        nix::unistd::geteuid().is_root()
    }
    fn user(&self, name: &str) -> Option<JobUser> {
        config::UserDb::lookup(&config::SystemUsers, name)
    }
    fn doctor_env(&self) -> &dyn doctor::Env {
        &doctor::SystemEnv
    }
    fn privileged(&self, user: &JobUser) -> Option<String> {
        if user.uid == 0 {
            return Some("it is root".into());
        }
        PRIVILEGED.iter().find_map(|g| {
            let grp = nix::unistd::Group::from_name(g).ok().flatten()?;
            (grp.gid.as_raw() == user.gid || grp.mem.contains(&user.name))
                .then(|| format!("it is in group {g}"))
        })
    }
    fn create_user(&self, name: &str) -> std::io::Result<()> {
        crate::service::create_user(name)
    }
    fn docker_available(&self) -> bool {
        crate::service::docker_group_access()
    }
    fn cpus(&self) -> u32 {
        std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(1))
    }
    fn service(&self) -> Service {
        crate::service::state()
    }
    fn service_binary(&self) -> std::io::Result<(PathBuf, Option<String>)> {
        let exe = crate::service::service_binary()?;
        let why = crate::service::not_root_only(&exe);
        Ok((exe, why))
    }
    fn install_service(&self, exe: &Path) -> std::io::Result<()> {
        crate::service::install(exe)
    }
    fn copy_is_current(&self) -> bool {
        crate::service::copy_is_current()
    }
    fn copy_blocked(&self) -> Option<String> {
        crate::service::copy_blocked()
    }
    fn lfs_state(&self) -> crate::lfs::State {
        crate::lfs::state()
    }
    fn set_lfs_filter(&self, fix: &crate::lfs::Fix) -> std::io::Result<()> {
        crate::lfs::set(fix)
    }
    fn definition_not_loaded(&self) -> bool {
        crate::service::definition_not_loaded()
    }
    fn runs_old_binary(&self) -> bool {
        matches!(crate::service::installed_binary(), Ok(Some(bin)) if crate::service::started_before(&bin))
    }
    fn repoint_service(
        &self,
        from: &Path,
        to: &Path,
        backup_dir: &Path,
    ) -> std::io::Result<Option<PathBuf>> {
        crate::service::repoint(from, to, backup_dir)
    }
    fn reload_service(&self, active: bool) -> std::io::Result<()> {
        crate::service::reload(active)
    }
    fn install_copy(&self) -> std::io::Result<PathBuf> {
        crate::service::install_copy()
    }
    fn start_service(&self, restart: bool) -> std::io::Result<()> {
        crate::service::start(restart)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("aule init sets up users and files under /etc/aule, so run it as root: sudo aule init")]
    NotRoot,
    #[error("setup cancelled; nothing was changed")]
    Cancelled,
    #[error("the token from --token-file can't be used, so nothing was changed: {0}")]
    BadToken(String),
    #[error("the existing config has problems; fix them first:\n{0}")]
    BadConfig(String),
    #[error("aule init --repair changes files only root can change, so run it as root: sudo {} init --repair", doctor::sh_quote(.0))]
    NotRootRepair(PathBuf),
    #[error("{} has no pools to check yet; add one with: sudo {} init", .0.display(), doctor::sh_quote(.1))]
    NoPools(PathBuf, PathBuf),
    #[error("{0}")]
    Io(#[from] std::io::Error),
    #[error("writing the config produced an invalid file, so the old one was restored: {0}")]
    Invalid(String),
}

/// What the wizard decided, before anything is written.
/// A record of the user's answers; each yes/no is its own question.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoolAnswers {
    pub name: String,
    pub scope: Scope,
    pub runner_group: String,
    pub labels: Vec<String>,
    /// Whether runners also get `self-hosted`, the OS and the arch.
    pub generic_labels: bool,
    pub slots: u32,
    pub user: String,
    pub create_user: bool,
    pub docker: bool,
    /// Jobs use Git LFS: `git-lfs` is a required tool.
    pub lfs: bool,
    pub toolcache: bool,
    pub cargo_cache: bool,
}

/// What `run` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    pub pool: String,
    pub doctor_failures: usize,
    pub service: Service,
}

/// Runs the wizard. `config_path` is where aule.toml lives (its secrets go
/// in `secrets/` next to it). `api_url` overrides GitHub's API root.
pub async fn run(
    prompt: &mut dyn Prompt,
    host: &dyn Host,
    config_path: &Path,
    api_url: Option<&str>,
) -> Result<Done, Error> {
    run_with_token(prompt, host, config_path, api_url, None).await
}

/// [`run`], with the token already given (`aule init --token-file`) instead
/// of asked for. It's checked the same way. A token that fails is an error
/// (`Error::BadToken`), unless the prompt is interactive: then init says
/// why and asks for one.
pub async fn run_with_token(
    prompt: &mut dyn Prompt,
    host: &dyn Host,
    config_path: &Path,
    api_url: Option<&str>,
    token: Option<String>,
) -> Result<Done, Error> {
    if !host.is_root() {
        return Err(Error::NotRoot);
    }
    let existing = Existing::load(config_path)?;
    if !existing.pools.is_empty() {
        prompt.say(&existing.pool_list(config_path));
        let choice = prompt.select(
            "What would you like to do?",
            &["Add a pool".into(), "Check and repair this host".into()],
            0,
        )?;
        if choice == 1 {
            return repair_host(prompt, host, config_path, existing.lfs).await;
        }
    }
    prompt.say("aulë setup: adds a pool of self-hosted GitHub Actions runners to this machine.");
    prompt.say("Nothing is changed until you confirm the summary at the end.\n");
    let api = api_url
        .map(str::to_owned)
        .or(existing.api_url.clone())
        .unwrap_or_else(|| "https://api.github.com".into());

    let mut fixes = ask_fixes(prompt, host)?;
    let (a, token) = ask_all(prompt, host, &existing, &api, token).await?;
    if a.lfs {
        fixes.look_at_lfs(prompt, host, false)?;
    }
    let plan = Plan {
        a: &a,
        token: &token,
        fixes: &fixes,
    };
    apply(prompt, host, config_path, &existing, &plan, &api)?;
    finish(prompt, host, config_path, &a, &fixes).await
}

/// `aule init --repair`: checks this host's setup and fixes what it can,
/// without adding a pool. On a healthy host it changes nothing.
pub async fn repair(
    prompt: &mut dyn Prompt,
    host: &dyn Host,
    config_path: &Path,
) -> Result<Done, Error> {
    // Named by its full path: plain `aule` under sudo may be another copy.
    if !host.is_root() {
        return Err(Error::NotRootRepair(host.service_binary()?.0));
    }
    let existing = Existing::load(config_path)?;
    if existing.pools.is_empty() {
        return Err(Error::NoPools(
            config_path.to_path_buf(),
            host.service_binary()?.0,
        ));
    }
    prompt.say(&existing.pool_list(config_path));
    repair_host(prompt, host, config_path, existing.lfs).await
}

/// The repair itself, for a host that has pools. `existing_lfs`: one of
/// them requires `git-lfs`.
async fn repair_host(
    prompt: &mut dyn Prompt,
    host: &dyn Host,
    config_path: &Path,
    existing_lfs: bool,
) -> Result<Done, Error> {
    prompt.say("aulë repair: checks this host's setup and fixes what it can.");
    prompt.say("Nothing is changed until you confirm.\n");

    let mut fixes = ask_fixes(prompt, host)?;
    if existing_lfs {
        fixes.look_at_lfs(prompt, host, true)?;
    }
    let changed = fixes.any();
    if changed {
        prompt.say("Summary");
        for line in fixes.lines(host, config_path) {
            prompt.say(&line);
        }
        if !prompt.confirm("Apply these changes?", true)? {
            return Err(Error::Cancelled);
        }
        fixes.apply(prompt, host, config_path)?;
    } else if !fixes.left_alone && fixes.binary == Binary::AsIs {
        prompt.say("✓ only root can change this aulë");
    }
    let left_alone = fixes.left_alone || fixes.lfs_failed.get();
    let copy = fixes.copy(host);
    // A definition changed by an earlier run that wasn't reloaded counts,
    // as does a copy from an earlier run that aulë wasn't restarted for.
    let reload = fixes.repoint.is_some() || host.definition_not_loaded();
    let restart = if reload {
        Restart::Offer(
            "Restart aulë on its new definition? Running jobs finish first, and init waits \
             for them.",
        )
    } else if fixes.binary == Binary::Copy {
        Restart::Offer("Restart aulë to run the new copy? Running jobs finish first.")
    } else if host.service() == Service::Active && host.runs_old_binary() {
        Restart::Offer(
            "aulë was started before its binary was last replaced, so it still runs the old \
             one. Restart it? Running jobs finish first.",
        )
    } else {
        Restart::NotNeeded
    };
    let step = ServiceStep {
        copy: copy.as_deref(),
        restart,
        reload,
    };
    let checked = check_and_start(prompt, host, config_path, None, &step).await?;
    if matches!(step.restart, Restart::Offer(_))
        && checked.service == Service::Active
        && !checked.acted
    {
        prompt.say(&format!(
            "aulë keeps running the old binary until it restarts: {}",
            step.restart_command()
        ));
    }
    prompt.say(if checked.failures > 0 {
        "\nNot done: see the failed checks above."
    } else if changed || checked.acted {
        "\nDone. Check on it with: aule status"
    } else if reload {
        "\nDone. Nothing was changed; aulë still runs its old definition."
    } else if !checked.binary_warned && !left_alone {
        "\nDone. Nothing needed changing."
    } else {
        "\nDone. Nothing was changed; see the warnings above."
    });
    Ok(Done {
        pool: String::new(),
        doctor_failures: checked.failures,
        service: checked.service,
    })
}

/// What `check_and_start` found and did.
struct Checked {
    /// Failed doctor checks.
    failures: usize,
    /// Doctor had something to say about the binary the service runs.
    /// Other warnings (a pool that uses Docker, say) are the admin's choices.
    binary_warned: bool,
    /// The service's state beforehand.
    service: Service,
    /// The service was installed, started or restarted.
    acted: bool,
}

/// What init fixes on the host itself. Decided by `ask_fixes` before
/// anything is written, listed in the summary, and made by `apply`.
struct Fixes {
    binary: Binary,
    /// Point the installed service from the first binary to the second.
    repoint: Option<(PathBuf, PathBuf)>,
    /// Set the Git LFS filter in git's system config.
    lfs: Option<crate::lfs::Fix>,
    /// Setting it failed; init carried on, and doctor reports it.
    lfs_failed: std::cell::Cell<bool>,
    /// Something was found that init won't fix: a fix was declined or
    /// can't be offered.
    left_alone: bool,
}

impl Fixes {
    fn any(&self) -> bool {
        self.binary == Binary::Copy || self.repoint.is_some() || self.lfs.is_some()
    }
    /// Step 4, for pools whose jobs use Git LFS: plans setting the filter
    /// if git's system config lacks it. `say_ok`: say so when it is there.
    fn look_at_lfs(
        &mut self,
        prompt: &mut dyn Prompt,
        host: &dyn Host,
        say_ok: bool,
    ) -> Result<(), Error> {
        use crate::lfs::State;
        match host.lfs_state() {
            State::Set => {
                if say_ok {
                    prompt.say("✓ git's system config has the Git LFS filter");
                }
            }
            State::Missing(fix) => self.lfs = Some(fix),
            State::NoGitLfs => {
                prompt.say(&format!(
                    "git-lfs isn't on the default PATH, and a pool's jobs need it. Install \
                     it (brew install git-lfs, or sudo apt install git-lfs), then run: sudo \
                     {} init --repair",
                    doctor::sh_quote(&host.service_binary()?.0)
                ));
                self.left_alone = true;
            }
            State::NoGit => {
                prompt.say("git isn't on the default PATH, so the Git LFS filter can't be set.");
                self.left_alone = true;
            }
            State::CantSet(why) => {
                prompt.say(&format!(
                    "The Git LFS filter can't be checked or set from here: {why}. If \
                     doctor's check below fails, set it as a user who can write that git's \
                     system config with: git lfs install --system"
                ));
                self.left_alone = true;
            }
        }
        Ok(())
    }
    /// The root-owned copy, when the service should run it.
    fn copy(&self, host: &dyn Host) -> Option<PathBuf> {
        (self.binary != Binary::AsIs).then(|| host.copy_path())
    }
    /// The summary's lines.
    fn lines(&self, host: &dyn Host, config_path: &Path) -> Vec<String> {
        let mut lines = Vec::new();
        if self.binary == Binary::Copy {
            lines.push(format!(
                "  • install a copy of this aulë at {} (root's, mode 755)",
                host.copy_path().display()
            ));
        }
        if let Some((from, to)) = &self.repoint {
            lines.push(format!(
                "  • point the service at {} (it runs {} now; the old definition is kept in {})",
                to.display(),
                from.display(),
                backup_dir(config_path).display()
            ));
        }
        if let Some(fix) = &self.lfs {
            lines.push(format!(
                "  • set the Git LFS filter in the system config of {} (git config --system, run as {})",
                fix.git.display(),
                fix.as_user.as_deref().unwrap_or("root")
            ));
        }
        lines
    }
    fn apply(
        &self,
        prompt: &mut dyn Prompt,
        host: &dyn Host,
        config_path: &Path,
    ) -> Result<(), Error> {
        if self.binary == Binary::Copy {
            let to = host.install_copy()?;
            prompt.say(&format!(
                "✓ installed a copy of this aulë at {}",
                to.display()
            ));
        }
        if let Some((from, to)) = &self.repoint {
            let kept = host.repoint_service(from, to, &backup_dir(config_path))?;
            prompt.say(&format!(
                "✓ the service's definition now runs {}{}",
                to.display(),
                kept.map_or_else(String::new, |k| format!(
                    " (the old one is {})",
                    k.display()
                ))
            ));
        }
        // A failure here doesn't stop the rest: the pool is still written,
        // and doctor's filter check keeps aulë from starting on it.
        if let Some(fix) = &self.lfs {
            match host.set_lfs_filter(fix) {
                Ok(()) => prompt.say("✓ set the Git LFS filter in git's system config"),
                Err(e) => {
                    prompt.say(&format!(
                        "✗ couldn't set the Git LFS filter: {e}. Set it as a user who can \
                         write that git's system config with: git lfs install --system"
                    ));
                    self.lfs_failed.set(true);
                }
            }
        }
        Ok(())
    }
}

/// Where the old service definition is kept: next to the config.
fn backup_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf()
}

/// What `check_and_start` does about the service once doctor passes.
struct ServiceStep<'a> {
    /// The root-owned copy, to install a missing service for.
    copy: Option<&'a Path>,
    restart: Restart<'a>,
    /// The service's definition changed: start it through a reload.
    reload: bool,
}

impl ServiceStep<'_> {
    fn start(&self, host: &dyn Host, active: bool) -> std::io::Result<()> {
        if self.reload {
            host.reload_service(active)
        } else {
            host.start_service(active)
        }
    }
    fn restart_command(&self) -> &'static str {
        if self.reload {
            crate::service::RELOAD_COMMAND
        } else {
            crate::service::RESTART_COMMAND
        }
    }
}

/// What to do about a running aulë once doctor passes.
enum Restart<'a> {
    /// Ask, with this question.
    Offer(&'a str),
    /// Nothing changed that a restart would pick up.
    NotNeeded,
}

/// Which binary the service should run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Binary {
    /// The one running init.
    AsIs,
    /// A root-owned copy of it, still to be installed.
    Copy,
    /// The root-owned copy that is already there.
    HaveCopy,
}

/// Steps 1 and 5, asked together. If anyone but root could change this
/// binary, offers a root-owned copy for the service to run; and if an
/// installed service runs another binary than the one it should, offers
/// to point it there. Nothing is written here.
fn ask_fixes(prompt: &mut dyn Prompt, host: &dyn Host) -> Result<Fixes, Error> {
    let copy_path = host.copy_path();
    let copy = copy_path.display();
    let (exe, why) = host.service_binary()?;
    let installed = !matches!(host.service(), Service::NotInstalled);
    let runs = if installed {
        host.doctor_env().service_binary().ok().flatten()
    } else {
        None
    };
    // init moves a service only from a full path to a file named aule. A
    // wrapper or a bare name is the admin's own setup; doctor reports it.
    // The same file under another name (a link) isn't another binary.
    let same = |a: &Path, b: &Path| {
        a == b
            || matches!((std::fs::canonicalize(a), std::fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
    };
    let movable = |to: &Path| {
        runs.clone().filter(|b| {
            !same(b, to) && b.is_absolute() && b.file_name() == Some(std::ffi::OsStr::new("aule"))
        })
    };
    let mut fixes = Fixes {
        binary: Binary::AsIs,
        repoint: None,
        lfs: None,
        lfs_failed: std::cell::Cell::new(false),
        left_alone: false,
    };
    let Some(why) = why else {
        // Only root can change this binary: the service should run it.
        if let Some(from) = movable(&exe) {
            prompt.say(&format!(
                "The service runs {}; this aulë is {}.",
                from.display(),
                exe.display()
            ));
            if prompt.confirm("Point the service at this aulë?", true)? {
                fixes.repoint = Some((from, exe));
            } else {
                fixes.left_alone = true;
            }
            prompt.say("");
        }
        return Ok(fixes);
    };
    let from = movable(&copy_path);
    // Already running from where the copy would go, so copying can't help;
    // or a service init won't move, which a copy would do nothing for.
    if exe == copy_path || (installed && from.is_none() && runs != Some(copy_path.clone())) {
        fixes.left_alone = true;
        return Ok(fixes);
    }
    // The service runs a binary only root can change already: moving it to
    // a copy of this one would gain nothing. doctor says the two differ.
    if from
        .as_ref()
        .is_some_and(|from| host.doctor_env().not_root_only(from).is_none())
    {
        return Ok(fixes);
    }
    if host.copy_is_current() {
        fixes.binary = Binary::HaveCopy;
        let Some(from) = from else {
            let runs = if installed { "runs" } else { "will run" };
            prompt.say(&format!(
                "✓ {copy} is a copy of this aulë that only root can change; the service {runs} it.\n"
            ));
            return Ok(fixes);
        };
        prompt.say(&format!(
            "✓ {copy} is a copy of this aulë that only root can change, but the service runs {}.",
            from.display()
        ));
        if prompt.confirm(&format!("Point the service at {copy}?"), true)? {
            fixes.repoint = Some((from, copy_path));
        } else {
            fixes.left_alone = true;
        }
        prompt.say("");
        return Ok(fixes);
    }
    prompt.say(&format!(
        "This aulë is {}. {why}, so they could change what the service runs as root.",
        exe.display()
    ));
    if let Some(blocked) = host.copy_blocked() {
        prompt.say(&format!(
            "A copy at {copy} would be no safer ({blocked}), so none is offered.\n"
        ));
        fixes.left_alone = true;
        return Ok(fixes);
    }
    let what_for = match (&from, installed) {
        (Some(_), _) => "and point the service at it",
        (None, true) => "which the service runs",
        (None, false) => "for the service to run",
    };
    if prompt.confirm(
        &format!("Install a copy that only root can change at {copy}, {what_for}?"),
        true,
    )? {
        fixes.binary = Binary::Copy;
        fixes.repoint = from.map(|from| (from, copy_path));
    } else {
        fixes.left_alone = true;
    }
    prompt.say("");
    Ok(fixes)
}

/// What `apply` writes once the summary is confirmed.
struct Plan<'a> {
    a: &'a PoolAnswers,
    token: &'a str,
    fixes: &'a Fixes,
}

/// Every question, in order. Nothing is written.
async fn ask_all(
    prompt: &mut dyn Prompt,
    host: &dyn Host,
    existing: &Existing,
    api: &str,
    given_token: Option<String>,
) -> Result<(PoolAnswers, String), Error> {
    let scope = ask_scope(prompt)?;
    let (client, token) = match given_token {
        Some(t) => given(prompt, &scope, api, t).await?,
        None => match reuse_token(prompt, existing, &scope, api).await? {
            Some(reused) => reused,
            None => ask_token(prompt, &scope, api).await?,
        },
    };
    let scope = match client.canonical_scope(&scope).await {
        Ok(canonical) => {
            if canonical != scope {
                prompt.say(&format!("  (GitHub spells it {})", describe(&canonical)));
            }
            canonical
        }
        Err(_) => scope,
    };
    let runner_group = ask_runner_group(prompt, &client, &scope).await?;
    let name = ask_pool_name(prompt, &scope, existing)?;
    let labels = ask_labels(prompt, &name)?;
    let generic_labels = labels.is_empty() || ask_generic_labels(prompt, &labels)?;
    let slots = ask_slots(prompt, host, existing)?;
    let (user, create_user) = ask_user(prompt, host, &name)?;
    let docker = host.docker_available()
        && prompt.confirm(
            "Do this pool's jobs use Docker? (gives jobs root-equivalent access to this machine)",
            false,
        )?;
    let lfs = prompt.confirm("Do this pool's jobs use Git LFS?", existing.lfs)?;
    let toolcache = prompt.confirm(
        "Keep a tool cache per slot (downloads from setup-node, setup-java, …)?",
        true,
    )?;
    let cargo_cache =
        prompt.confirm("Keep a Cargo build cache per slot (Rust projects)?", false)?;
    let a = PoolAnswers {
        name,
        scope,
        runner_group,
        labels,
        generic_labels,
        slots,
        user,
        create_user,
        docker,
        lfs,
        toolcache,
        cargo_cache,
    };
    Ok((a, token))
}

/// Shows the summary and, once confirmed, makes the changes. Returns the
/// token file.
fn apply(
    prompt: &mut dyn Prompt,
    host: &dyn Host,
    config_path: &Path,
    existing: &Existing,
    plan: &Plan,
    api: &str,
) -> Result<PathBuf, Error> {
    let (a, token) = (plan.a, plan.token);
    let secrets = config_path
        .parent()
        .unwrap_or(Path::new("/etc/aule"))
        .join("secrets");
    let token_file = secrets.join(format!("{}.token", a.name));
    let block = pool_toml(a, &token_file);
    prompt.say("\nSummary");
    for line in plan.fixes.lines(host, config_path) {
        prompt.say(&line);
    }
    if a.create_user {
        prompt.say(&format!(
            "  • create user {} (locked password, no extra groups)",
            a.user
        ));
    }
    prompt.say(&format!(
        "  • save the token to {} (root only)",
        token_file.display()
    ));
    prompt.say(&format!(
        "  • {} {}",
        if existing.file_exists && !existing.template {
            "add to"
        } else {
            "create"
        },
        config_path.display()
    ));
    for line in block.lines() {
        prompt.say(&format!("      {line}"));
    }
    if !prompt.confirm("Apply these changes?", true)? {
        return Err(Error::Cancelled);
    }

    plan.fixes.apply(prompt, host, config_path)?;
    if a.create_user {
        host.create_user(&a.user)?;
        prompt.say(&format!("✓ created user {}", a.user));
    }
    write_token(&secrets, &token_file, token)?;
    prompt.say(&format!("✓ saved the token to {}", token_file.display()));
    write_config(config_path, existing, a, &token_file, api)?;
    prompt.say(&format!("✓ updated {}", config_path.display()));
    Ok(token_file)
}

/// Offers to write the service definition (for this binary) and start
/// aulë. Returns whether it did.
/// `copy` is the root-owned copy, when init installed or found one.
fn install_and_start(
    prompt: &mut dyn Prompt,
    host: &dyn Host,
    copy: Option<&Path>,
) -> Result<bool, Error> {
    let (exe, why) = match copy {
        Some(copy) => (copy.to_path_buf(), None),
        None => host.service_binary()?,
    };
    prompt.say(&format!(
        "\naulë isn't installed as a system service yet. It would run {} as root, from {}.",
        exe.display(),
        crate::service::DEFINITION
    ));
    if let Some(why) = &why {
        prompt.say(&format!(
            "⚠ {why}, so they could change what runs as root. To avoid that, copy aulë to \
             /usr/local/bin (sudo install -o root -m 755 {} /usr/local/bin/aule) and run \
             /usr/local/bin/aule init.",
            exe.display()
        ));
    }
    let yes = prompt.confirm(
        "Install the service and start aulë now (and at every boot)?",
        why.is_none(),
    )?;
    if yes {
        host.install_service(&exe)?;
        host.start_service(false)?;
        prompt.say("✓ installed the service and started aulë");
    } else {
        prompt.say(&format!(
            "Not installed. Later: run aule init again, or sudo bash packaging/install.sh and {}",
            crate::service::ENABLE_COMMAND
        ));
    }
    Ok(yes)
}

/// Runs `aule doctor` (on `pool`, or on every pool), prints it, and when
/// nothing failed installs, starts or restarts the service.
async fn check_and_start(
    prompt: &mut dyn Prompt,
    host: &dyn Host,
    config_path: &Path,
    pool: Option<&str>,
    step: &ServiceStep<'_>,
) -> Result<Checked, Error> {
    prompt.say(if pool.is_some() {
        "\nChecking the new pool (aule doctor):"
    } else {
        "\nChecking this host (aule doctor):"
    });
    let checks = doctor::run(config_path, pool, host.doctor_env()).await;
    let service = host.service();
    for c in &checks {
        // No service yet: init offers to install it just below.
        // A failure is always shown: it stops init below.
        if matches!(service, Service::NotInstalled)
            && c.what == doctor::SERVICE_BINARY
            && c.status != Status::Fail
        {
            continue;
        }
        prompt.say(&format!("  {c}"));
    }
    let count = |s: Status| checks.iter().filter(|c| c.status == s).count();
    let mut checked = Checked {
        failures: count(Status::Fail),
        binary_warned: checks
            .iter()
            .any(|c| c.what == doctor::SERVICE_BINARY && c.status != Status::Pass),
        service,
        acted: false,
    };
    // When doctor couldn't tell which binary the service runs, the admin
    // has to say yes. (A binary others can change is a failed check, and
    // returns just below.)
    let binary_ok = !checks
        .iter()
        .any(|c| c.what == doctor::SERVICE_BINARY && c.detail.contains(doctor::UNVERIFIED));

    if checked.failures > 0 {
        prompt.say(&format!(
            "\nFix the failed checks, then start aulë with: {}",
            step.restart_command()
        ));
        return Ok(checked);
    }
    match service {
        Service::NotInstalled => checked.acted = install_and_start(prompt, host, step.copy)?,
        Service::Inactive => {
            if prompt.confirm("Start aulë now (and at every boot)?", binary_ok)? {
                step.start(host, false)?;
                prompt.say("✓ started aulë");
                checked.acted = true;
            }
        }
        Service::Active => match step.restart {
            Restart::Offer(question) => {
                if prompt.confirm(question, binary_ok)? {
                    step.start(host, true)?;
                    prompt.say("✓ restarted aulë");
                    checked.acted = true;
                }
            }
            Restart::NotNeeded => prompt.say("✓ aulë is running; nothing changed, so no restart"),
        },
    }
    Ok(checked)
}

/// Runs `aule doctor` on the new pool and offers to start aulë.
async fn finish(
    prompt: &mut dyn Prompt,
    host: &dyn Host,
    config_path: &Path,
    a: &PoolAnswers,
    fixes: &Fixes,
) -> Result<Done, Error> {
    let copy = fixes.copy(host);
    let reload = fixes.repoint.is_some() || host.definition_not_loaded();
    let step = ServiceStep {
        copy: copy.as_deref(),
        restart: Restart::Offer(if reload {
            "Restart aulë on its new definition, to start the new pool? Running jobs finish \
             first, and init waits for them."
        } else {
            "Restart aulë to start the new pool? Running jobs finish first."
        }),
        reload,
    };
    let Checked {
        failures: doctor_failures,
        service,
        acted,
        ..
    } = check_and_start(prompt, host, config_path, Some(&a.name), &step).await?;
    if reload && doctor_failures == 0 && service == Service::Active && !acted {
        prompt.say(&format!(
            "aulë keeps running its old definition until it restarts: {}",
            step.restart_command()
        ));
    }
    let runs_on = if a.generic_labels {
        let mut l = vec!["self-hosted".to_owned()];
        l.extend(a.labels.iter().cloned());
        format!("[{}]", l.join(", "))
    } else if a.labels.len() == 1 {
        a.labels[0].clone()
    } else {
        format!("[{}]", a.labels.join(", "))
    };
    prompt.say(&format!(
        "\nDone. Check on it with: aule status\nIn workflows, target it with: runs-on: {runs_on}"
    ));
    Ok(Done {
        pool: a.name.clone(),
        doctor_failures,
        service,
    })
}

/// The config as it is now.
struct Existing {
    file_exists: bool,
    /// The example install.sh writes; replaced, not added to.
    template: bool,
    text: String,
    pools: Vec<(String, u32)>,
    /// A pool requires `git-lfs`.
    lfs: bool,
    /// Each pool's name, where it registers, and its token file.
    tokens: Vec<(String, Scope, PathBuf)>,
    api_url: Option<String>,
}

impl Existing {
    fn load(path: &Path) -> Result<Self, Error> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Existing {
                    file_exists: false,
                    template: false,
                    text: String::new(),
                    pools: vec![],
                    lfs: false,
                    tokens: vec![],
                    api_url: None,
                });
            }
            Err(e) => return Err(e.into()),
        };
        let cfg = Config::load(path).map_err(|e| Error::BadConfig(e.to_string()))?;
        let template = cfg.pools.len() == 1
            && cfg
                .pools
                .get("example")
                .is_some_and(|p| p.scope.org.as_deref() == Some("YourOrg"));
        let pools = if template {
            vec![]
        } else {
            cfg.pools
                .iter()
                .map(|(n, p)| (n.clone(), p.slots))
                .collect()
        };
        let api_url = (cfg.api_url != "https://api.github.com").then(|| cfg.api_url.clone());
        let lfs = !template
            && cfg
                .pools
                .values()
                .any(|p| p.require_tools.iter().any(|t| t == "git-lfs"));
        let tokens = if template {
            vec![]
        } else {
            cfg.pools
                .iter()
                .filter_map(|(name, p)| {
                    let scope = match (&p.scope.org, &p.scope.repo) {
                        (Some(org), _) => Scope::Org(org.clone()),
                        (None, Some(repo)) => {
                            let (owner, repo) = repo.split_once('/')?;
                            Scope::Repo {
                                owner: owner.into(),
                                repo: repo.into(),
                            }
                        }
                        (None, None) => return None,
                    };
                    Some((name.clone(), scope, p.auth.token_file.clone()?))
                })
                .collect()
        };
        Ok(Existing {
            file_exists: true,
            template,
            text,
            pools,
            lfs,
            tokens,
            api_url,
        })
    }

    /// One line naming the pools in the config.
    fn pool_list(&self, config_path: &Path) -> String {
        let list: Vec<String> = self
            .pools
            .iter()
            .map(|(n, s)| format!("{n} ({s} slots)"))
            .collect();
        format!(
            "Existing pools in {}: {}\n",
            config_path.display(),
            list.join(", ")
        )
    }
    fn slots(&self) -> u32 {
        self.pools.iter().map(|(_, s)| s).sum()
    }
}

fn ask_scope(prompt: &mut dyn Prompt) -> Result<Scope, Error> {
    let kinds = [
        "An organization (all its repositories can use the runners)".to_owned(),
        "A single repository".to_owned(),
    ];
    let k = prompt.select("Where should the runners be registered?", &kinds, 0)?;
    loop {
        if k == 0 {
            let org = prompt
                .input("Organization name (as in github.com/<org>)", "")?
                .trim()
                .to_owned();
            if !org.is_empty() && !org.contains('/') && !org.contains(char::is_whitespace) {
                return Ok(Scope::Org(org));
            }
            prompt.say("  That doesn't look like an organization name.");
        } else {
            let r = prompt
                .input("Repository (owner/name)", "")?
                .trim()
                .to_owned();
            if let Some((owner, repo)) = r.split_once('/')
                && !owner.is_empty()
                && !repo.is_empty()
                && !repo.contains('/')
            {
                return Ok(Scope::Repo {
                    owner: owner.into(),
                    repo: repo.into(),
                });
            }
            prompt.say("  Use the form owner/name.");
        }
    }
}

/// What a token needs, in words, for `scope`.
fn token_help(scope: &Scope) -> String {
    match scope {
        Scope::Org(org) => format!(
            "Create a fine-grained token at https://github.com/settings/personal-access-tokens/new\n  \
             resource owner: {org}; organization permission \"Self-hosted runners\": Read and write; nothing else.\n  \
             (A classic token needs the admin:org scope.)"
        ),
        Scope::Repo { owner, repo } => format!(
            "Create a fine-grained token at https://github.com/settings/personal-access-tokens/new\n  \
             resource owner: {owner}; repository {owner}/{repo}; permission \"Administration\": Read and write.\n  \
             (A classic token needs the repo scope.)"
        ),
    }
}

/// Checks a token given up front.
async fn given(
    prompt: &mut dyn Prompt,
    scope: &Scope,
    api: &str,
    token: String,
) -> Result<(Client, String), Error> {
    let client = Client::with_base(api, Secret::new(token.clone()))
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    match check_token(&client, scope).await {
        Ok(summary) => {
            prompt.say(&format!("  ✓ {summary}"));
            Ok((client, token))
        }
        // Someone is there to type another one: explain, and ask.
        Err(why) if prompt.interactive() => {
            prompt.say(&format!(
                "  ✗ the token from --token-file can't be used: {why}"
            ));
            ask_token(prompt, scope, api).await
        }
        Err(why) => Err(Error::BadToken(format!("{why}\n{}", token_help(scope)))),
    }
}

/// Step 2. Offers the token another pool already uses for the same
/// organization or repository, if GitHub still accepts it there. The new
/// pool gets its own copy of it. `None`: ask for one.
async fn reuse_token(
    prompt: &mut dyn Prompt,
    existing: &Existing,
    scope: &Scope,
    api: &str,
) -> Result<Option<(Client, String)>, Error> {
    let same = |other: &Scope| describe(other).eq_ignore_ascii_case(&describe(scope));
    for (pool, _, file) in existing.tokens.iter().filter(|(_, s, _)| same(s)) {
        // A file that can't be read is doctor's to report.
        let Ok(token) = std::fs::read_to_string(file).map(|t| t.trim().to_owned()) else {
            continue;
        };
        if token.is_empty() {
            continue;
        }
        let client = Client::with_base(api, Secret::new(token.clone()))
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        match check_token(&client, scope).await {
            Ok(summary) => {
                prompt.say(&format!(
                    "Pool {pool} already has a token for {} ({}).\n  ✓ {summary}",
                    describe(scope),
                    file.display()
                ));
                if prompt.confirm("Use the same token for this pool?", true)? {
                    return Ok(Some((client, token)));
                }
                return Ok(None);
            }
            Err(TokenError::Rejected(why)) => prompt.say(&format!(
                "Pool {pool}'s token ({}) can't be used here: {why}",
                file.display()
            )),
            // GitHub can't be asked: the other pools' tokens would fare no
            // better, each after its own timeout.
            Err(TokenError::Unchecked(why)) => {
                prompt.say(&format!(
                    "The tokens other pools use weren't checked for reuse: {why}"
                ));
                return Ok(None);
            }
        }
    }
    Ok(None)
}

async fn ask_token(
    prompt: &mut dyn Prompt,
    scope: &Scope,
    api: &str,
) -> Result<(Client, String), Error> {
    prompt.say(&token_help(scope));
    loop {
        let token = prompt.secret("Token (input is hidden)")?.trim().to_owned();
        if token.is_empty() {
            if prompt.confirm("No token entered. Try again?", true)? {
                continue;
            }
            return Err(Error::Cancelled);
        }
        let client = Client::with_base(api, Secret::new(token.clone()))
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        match check_token(&client, scope).await {
            Ok(summary) => {
                prompt.say(&format!("  ✓ {summary}"));
                return Ok((client, token));
            }
            Err(why) => {
                prompt.say(&format!("  ✗ {why}"));
                if !prompt.confirm("Try another token?", true)? {
                    return Err(Error::Cancelled);
                }
            }
        }
    }
}

/// Checks the token works and can manage runners in `scope`.
/// Why a token didn't pass `check_token`.
enum TokenError {
    /// GitHub answered: the token is bad, or can't manage runners there.
    Rejected(String),
    /// GitHub couldn't be asked (the network, a rate limit, an outage), so
    /// nothing is known about the token.
    Unchecked(String),
}

impl std::fmt::Display for TokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (TokenError::Rejected(why) | TokenError::Unchecked(why)) = self;
        f.write_str(why)
    }
}

async fn check_token(client: &Client, scope: &Scope) -> Result<String, TokenError> {
    use TokenError::{Rejected, Unchecked};
    let info = client.token_info().await.map_err(|e| match e {
        github::Error::Fatal { status: 401, .. } => {
            Rejected("GitHub rejected this token (bad credentials, expired or revoked).".to_owned())
        }
        e => Unchecked(format!("couldn't check the token: {e}")),
    })?;
    let where_ = match scope {
        Scope::Org(o) => format!("organization {o}"),
        Scope::Repo { owner, repo } => format!("repository {owner}/{repo}"),
    };
    let runners = client.list_runners(scope).await.map_err(|e| match e {
        github::Error::Fatal { status: 403 | 404, .. } => Rejected(format!(
            "the token works ({}) but can't manage runners in {where_}. Check the resource owner and the permission above.",
            info.login
        )),
        e => Unchecked(format!("couldn't list runners in {where_}: {e}")),
    })?;
    let mut s = format!(
        "token for {} ({}) can manage runners in {where_} ({} registered)",
        info.login,
        kind(info.kind),
        runners.len()
    );
    if let Some(exp) = info.expires {
        let _ = write!(s, "; it expires {exp}");
    }
    Ok(s)
}

fn describe(scope: &Scope) -> String {
    match scope {
        Scope::Org(o) => o.clone(),
        Scope::Repo { owner, repo } => format!("{owner}/{repo}"),
    }
}

fn kind(k: TokenKind) -> &'static str {
    match k {
        TokenKind::Classic => "classic",
        TokenKind::FineGrained => "fine-grained",
        TokenKind::Other => "token",
    }
}

async fn ask_runner_group(
    prompt: &mut dyn Prompt,
    client: &Client,
    scope: &Scope,
) -> Result<String, Error> {
    let Scope::Org(org) = scope else {
        return Ok("Default".into());
    };
    let groups: Vec<RunnerGroup> = match client.list_runner_groups(org).await {
        Ok(g) if !g.is_empty() => g,
        Ok(_) | Err(_) => {
            prompt.say("  (couldn't list runner groups; using Default)");
            return Ok("Default".into());
        }
    };
    if let [only] = groups.as_slice() {
        prompt.say(&format!(
            "  Runner group: {} ({} repositories)",
            only.name, only.visibility
        ));
        return Ok(only.name.clone());
    }
    let items: Vec<String> = groups
        .iter()
        .map(|g| format!("{} ({} repositories)", g.name, g.visibility))
        .collect();
    let default = groups.iter().position(|g| g.name == "Default").unwrap_or(0);
    let i = prompt.select("Runner group", &items, default)?;
    Ok(groups[i].name.clone())
}

/// A pool name from an org or repo name: lowercase letters, digits, '-'.
#[must_use]
pub fn suggest_name(scope: &Scope, taken: &[String]) -> String {
    let raw = match scope {
        Scope::Org(o) => o.as_str(),
        Scope::Repo { repo, .. } => repo.as_str(),
    };
    let mut base: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    base.truncate(30);
    if base.is_empty() {
        base = "pool".into();
    }
    if !taken.contains(&base) {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

fn ask_pool_name(
    prompt: &mut dyn Prompt,
    scope: &Scope,
    existing: &Existing,
) -> Result<String, Error> {
    let taken: Vec<String> = existing.pools.iter().map(|(n, _)| n.clone()).collect();
    let suggested = suggest_name(scope, &taken);
    loop {
        let name = prompt.input("Pool name", &suggested)?.trim().to_owned();
        if taken.contains(&name) {
            prompt.say(&format!("  There's already a pool called {name}."));
        } else if valid_name(&name) {
            return Ok(name);
        } else {
            prompt.say("  Use lowercase letters, digits and '-', starting with a letter or digit.");
        }
    }
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 32
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Splits "a, b c" into labels, dropping the defaults GitHub adds anyway.
pub fn parse_labels(s: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for l in s
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|l| !l.is_empty())
    {
        if ["self-hosted", "linux", "x64", "arm64", "macos"]
            .contains(&l.to_ascii_lowercase().as_str())
        {
            continue;
        }
        if !l
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(format!(
                "label {l:?} can only use letters, digits, '-', '_' and '.'"
            ));
        }
        if !out.iter().any(|x| x.eq_ignore_ascii_case(l)) {
            out.push(l.to_owned());
        }
    }
    Ok(out)
}

/// Suggests the pool's name as its label. Without a label of its own, a
/// pool takes every job that asks only for `self-hosted` and the OS, jobs
/// meant for other runners included, so that needs an explicit yes.
fn ask_labels(prompt: &mut dyn Prompt, pool: &str) -> Result<Vec<String>, Error> {
    let base = config::default_labels(std::env::consts::OS, std::env::consts::ARCH).join(", ");
    prompt.say(&format!(
        "Workflows pick runners by label. Runners get {base} too (unless you choose otherwise next), so give this pool one of its own."
    ));
    loop {
        let raw = prompt.input("Labels, comma-separated", pool)?;
        match parse_labels(&raw) {
            Ok(l) if l.is_empty() => {
                prompt.say(&format!(
                    "  With no label of its own, this pool takes any job with runs-on: [{base}], \
                     including jobs meant for other runners."
                ));
                if prompt.confirm("Use no label of its own anyway?", false)? {
                    return Ok(l);
                }
            }
            Ok(l) => return Ok(l),
            Err(e) => prompt.say(&format!("  {e}")),
        }
    }
}

/// Whether runners also get `self-hosted`, the OS and the arch. Without
/// them, only jobs naming one of `labels` land on this pool.
fn ask_generic_labels(prompt: &mut dyn Prompt, labels: &[String]) -> Result<bool, Error> {
    let base = config::default_labels(std::env::consts::OS, std::env::consts::ARCH).join(", ");
    prompt.say(&format!(
        "GitHub gives a job to any runner that has all the labels it asks for. With {base} on \
         its runners, this pool also takes jobs that ask only for those, such as runs-on: \
         [{base}]. Without them it takes only jobs that name its labels, and workflows then \
         target it with runs-on: {}, not [self-hosted, …].",
        labels[0]
    ));
    let only_own = prompt.confirm(
        &format!("Take only jobs that name this pool's labels (no {base} labels)?"),
        false,
    )?;
    Ok(!only_own)
}

/// Half the CPU threads not already given to slots, between 1 and 8.
#[must_use]
pub fn suggest_slots(cpus: u32, existing_slots: u32) -> u32 {
    (cpus.saturating_sub(existing_slots) / 2).clamp(1, 8)
}

fn ask_slots(prompt: &mut dyn Prompt, host: &dyn Host, existing: &Existing) -> Result<u32, Error> {
    let (cpus, used) = (host.cpus(), existing.slots());
    let suggested = suggest_slots(cpus, used);
    prompt.say(&format!(
        "This machine has {cpus} CPU threads{}. Each slot runs one job at a time.",
        if used > 0 {
            format!(" and already runs {used} slots")
        } else {
            String::new()
        }
    ));
    loop {
        let raw = prompt.input("How many slots (runners at once)?", &suggested.to_string())?;
        match raw.trim().parse::<u32>() {
            Ok(n) if (1..=64).contains(&n) => return Ok(n),
            _ => prompt.say("  Enter a number from 1 to 64."),
        }
    }
}

fn ask_user(prompt: &mut dyn Prompt, host: &dyn Host, pool: &str) -> Result<(String, bool), Error> {
    prompt.say("Jobs run as an unprivileged user of their own, not as you.");
    let suggested = format!("aule-{pool}");
    loop {
        let name = prompt.input("Job user", &suggested)?.trim().to_owned();
        if name.is_empty() || name == "root" {
            prompt.say("  Pick an unprivileged user name.");
            continue;
        }
        match host.user(&name) {
            Some(u) => {
                if let Some(why) = host.privileged(&u) {
                    prompt.say(&format!(
                        "  {name} can't run jobs: {why}. Pick another user."
                    ));
                    continue;
                }
                prompt.say(&format!(
                    "  Using the existing user {name} (uid {}).",
                    u.uid
                ));
                return Ok((name, false));
            }
            None => {
                if prompt.confirm(&format!("User {name} doesn't exist. Create it?"), true)? {
                    return Ok((name, true));
                }
            }
        }
    }
}

/// The `[pools.<name>]` table, as TOML text.
#[must_use]
pub fn pool_toml(a: &PoolAnswers, token_file: &Path) -> String {
    let mut doc = toml_edit::DocumentMut::new();
    insert_pool(&mut doc, a, token_file);
    doc.to_string().trim().to_owned()
}

fn insert_pool(doc: &mut toml_edit::DocumentMut, a: &PoolAnswers, token_file: &Path) {
    use toml_edit::{Array, InlineTable, Item, Table, value};
    let mut t = Table::new();
    let mut scope = InlineTable::new();
    match &a.scope {
        Scope::Org(o) => {
            scope.insert("org", o.as_str().into());
        }
        Scope::Repo { owner, repo } => {
            scope.insert("repo", format!("{owner}/{repo}").into());
        }
    }
    t.insert("scope", value(scope));
    let mut auth = InlineTable::new();
    auth.insert("token_file", token_file.display().to_string().into());
    t.insert("auth", value(auth));
    t.insert("slots", value(i64::from(a.slots)));
    if !a.labels.is_empty() {
        t.insert(
            "labels",
            value(a.labels.iter().map(String::as_str).collect::<Array>()),
        );
    }
    if !a.generic_labels {
        t.insert("generic_labels", value(false));
    }
    if a.runner_group != "Default" {
        t.insert("runner_group", value(a.runner_group.as_str()));
    }
    t.insert("user", value(a.user.as_str()));
    if a.docker {
        t.insert("group", value("docker"));
    }
    let mut tools: Array = ["git", "bash"].into_iter().collect();
    if a.docker {
        tools.push("docker");
    }
    if a.lfs {
        tools.push("git-lfs");
    }
    t.insert("require_tools", value(tools));
    let mut caches = Array::new();
    for (name, env) in [
        ("toolcache", "RUNNER_TOOL_CACHE"),
        ("cargo-target", "CARGO_TARGET_DIR"),
    ]
    .into_iter()
    .filter(|(n, _)| {
        if *n == "toolcache" {
            a.toolcache
        } else {
            a.cargo_cache
        }
    }) {
        let mut c = InlineTable::new();
        c.insert("name", name.into());
        c.insert("env", env.into());
        caches.push(c);
    }
    if !caches.is_empty() {
        t.insert("caches", value(caches));
    }
    if doc.get("pools").is_none() {
        let mut pools = Table::new();
        pools.set_implicit(true);
        doc.insert("pools", Item::Table(pools));
    }
    doc["pools"][&a.name] = Item::Table(t);
}

fn write_token(secrets: &Path, file: &Path, token: &str) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    // The config folder first, with the usual mode, so only secrets/ is
    // root-only (a recursive create would make both 700).
    if let Some(parent) = secrets.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(secrets)?;
    std::fs::set_permissions(secrets, std::fs::Permissions::from_mode(0o700))?;
    let tmp = file.with_extension("token.tmp");
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        std::io::Write::write_all(&mut f, format!("{token}\n").as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, file)
}

/// Adds the pool to the config (or writes a new one), keeping a backup and
/// every comment. The result is validated; if it's invalid, the old file
/// comes back.
fn write_config(
    path: &Path,
    existing: &Existing,
    a: &PoolAnswers,
    token_file: &Path,
    api: &str,
) -> Result<(), Error> {
    let mut doc: toml_edit::DocumentMut = if existing.file_exists && !existing.template {
        existing
            .text
            .parse()
            .map_err(|e: toml_edit::TomlError| Error::BadConfig(e.to_string()))?
    } else {
        let mut d: toml_edit::DocumentMut =
            "# aulë: written by `aule init`. See SPEC.md §10 for every key.\n\
             # Stopping waits this long for running jobs, then cuts them off.\n\
             shutdown_grace = \"30m\"\n"
                .parse()
                .expect("static TOML");
        d.set_implicit(false);
        d
    };
    // A non-default API (GitHub Enterprise Server) has to stay with the pool.
    if api != "https://api.github.com" && doc.get("api_url").is_none() {
        doc.insert("api_url", toml_edit::value(api));
    }
    insert_pool(&mut doc, a, token_file);
    let backup: Option<PathBuf> = if existing.file_exists {
        let b = path.with_extension(format!("toml.bak-{}", unix_now()));
        std::fs::copy(path, &b)?;
        Some(b)
    } else {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        None
    };
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, doc.to_string())?;
    std::fs::set_permissions(&tmp, std::os::unix::fs::PermissionsExt::from_mode(0o644))?;
    std::fs::rename(&tmp, path)?;
    if let Err(e) = Config::load(path) {
        if let Some(b) = backup {
            std::fs::copy(&b, path)?;
        } else {
            let _ = std::fs::remove_file(path);
        }
        return Err(Error::Invalid(e.to_string()));
    }
    Ok(())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_pool_names() {
        assert_eq!(
            suggest_name(&Scope::Org("SkepticDogSoftware".into()), &[]),
            "skepticdogsoftware"
        );
        assert_eq!(
            suggest_name(&Scope::Org("audit_RAMP".into()), &[]),
            "audit-ramp"
        );
        let repo = Scope::Repo {
            owner: "o".into(),
            repo: "My.Site".into(),
        };
        assert_eq!(suggest_name(&repo, &["my-site".into()]), "my-site-2");
    }

    #[test]
    fn parses_labels() {
        assert_eq!(
            parse_labels("gpu, big-disk  gpu").unwrap(),
            ["gpu", "big-disk"]
        );
        assert_eq!(
            parse_labels("self-hosted,Linux,X64").unwrap(),
            Vec::<String>::new()
        );
        assert!(parse_labels("bad/label").is_err());
    }

    #[test]
    fn suggests_slots() {
        assert_eq!(suggest_slots(12, 5), 3);
        assert_eq!(suggest_slots(12, 0), 6);
        assert_eq!(suggest_slots(4, 10), 1);
        assert_eq!(suggest_slots(64, 0), 8);
    }

    #[test]
    fn renders_a_pool_table() {
        let a = PoolAnswers {
            name: "audit".into(),
            scope: Scope::Org("auditRAMP".into()),
            runner_group: "Default".into(),
            labels: vec![],
            generic_labels: true,
            slots: 6,
            user: "aule-audit".into(),
            create_user: true,
            docker: true,
            lfs: false,
            toolcache: true,
            cargo_cache: false,
        };
        let t = pool_toml(&a, Path::new("/etc/aule/secrets/audit.token"));
        assert!(t.starts_with("[pools.audit]"), "{t}");
        for want in [
            r#"scope = { org = "auditRAMP" }"#,
            r#"auth = { token_file = "/etc/aule/secrets/audit.token" }"#,
            "slots = 6",
            r#"group = "docker""#,
            r#"require_tools = ["git", "bash", "docker"]"#,
            r#"caches = [{ name = "toolcache", env = "RUNNER_TOOL_CACHE" }]"#,
        ] {
            assert!(t.contains(want), "missing {want:?} in:\n{t}");
        }
        assert!(!t.contains("runner_group") && !t.contains("labels"), "{t}");
    }
}
