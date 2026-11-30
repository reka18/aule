//! `aule doctor` (SPEC §6): preflight checks. Each check passes, warns or
//! fails, and any failure makes the command exit non-zero.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use crate::config::{Config, JobUser, PoolPlan, SystemUsers, UserDb};
use crate::github::{Client, Scope, TokenKind};
use crate::runner::dist;
use crate::secret::Secret;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub status: Status,
    pub what: String,
    pub detail: String,
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mark = match self.status {
            Status::Pass => "✓",
            Status::Warn => "!",
            Status::Fail => "✗",
        };
        write!(
            f,
            "{mark} {}: {}",
            printable(&self.what),
            printable(&self.detail)
        )
    }
}

/// `s` with control characters escaped (`\u{1b}`, `\r`, …). Some details
/// quote files a job can write, and doctor prints to an admin's terminal:
/// raw escape sequences could rewrite what it shows.
fn printable(s: &str) -> std::borrow::Cow<'_, str> {
    // Control characters, and the invisible ones that reorder or hide text
    // (bidi controls, zero-width characters, line and paragraph separators).
    let hidden = |c: char| {
        c.is_control()
            || matches!(c,
                '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{feff}')
    };
    if s.chars().any(hidden) {
        s.chars()
            .map(|c| {
                if hidden(c) {
                    c.escape_unicode().to_string()
                } else {
                    c.to_string()
                }
            })
            .collect::<String>()
            .into()
    } else {
        s.into()
    }
}

fn check(status: Status, what: impl Into<String>, detail: impl Into<String>) -> Check {
    Check {
        status,
        what: what.into(),
        detail: detail.into(),
    }
}

/// Groups that give a job user root, or the equivalent (SPEC §9).
const PRIVILEGED_GROUPS: &[&str] = &["sudo", "admin", "wheel", "docker", "adm", "root"];

/// What the checks look up on the machine, so tests can supply their own.
pub trait Env {
    /// The accounts and groups job users are checked against.
    fn users(&self) -> &dyn UserDb;
    /// Where `tool` is on `path` (a `:`-separated PATH), if it's there.
    fn find_tool(&self, tool: &str, path: &str) -> Option<PathBuf> {
        find_in_path(tool, path)
    }
    /// `git config --show-origin --get key` from the system and
    /// command-line scopes only (`GIT_CONFIG_GLOBAL=/dev/null`), run by
    /// doctor's own user with the slot's environment. `Ok(None)` when unset.
    fn git_config(
        &self,
        git: &Path,
        env: &BTreeMap<String, String>,
        key: &str,
    ) -> Result<Option<String>, String> {
        git_config(git, env, key)
    }
    /// The binary aulë's service runs, from its definition. `Ok(None)` when
    /// the service isn't installed.
    fn service_binary(&self) -> Result<Option<PathBuf>, String> {
        crate::service::installed_binary()
    }
    /// The binary running doctor.
    fn current_exe(&self) -> std::io::Result<PathBuf> {
        std::env::current_exe()
    }
    /// Why someone other than root could change `exe`; `None` if only root can.
    fn not_root_only(&self, exe: &Path) -> Option<String> {
        crate::service::not_root_only(exe)
    }
    /// Why a copy there would be no safer; `None` when init can make one.
    fn copy_blocked(&self) -> Option<String> {
        crate::service::copy_blocked()
    }
    /// macOS: the developer folder `/usr/bin/git` and Apple's other tool
    /// shims run from when no `DEVELOPER_DIR` is set, or why there is
    /// none. `None` on other systems, which have no such shims.
    fn developer_dir(&self) -> Option<Result<PathBuf, String>> {
        developer_dir()
    }
    /// Where `aule init` keeps its root-owned copy of aulë.
    fn root_copy(&self) -> PathBuf {
        PathBuf::from(crate::service::ROOT_COPY)
    }
}

/// This machine.
pub struct SystemEnv;

impl Env for SystemEnv {
    fn users(&self) -> &dyn UserDb {
        &SystemUsers
    }
}

/// Runs every check for `pool` (or all pools) against `env`. Never errors:
/// a problem is a failed check.
pub async fn run(config_path: &Path, pool: Option<&str>, env: &dyn Env) -> Vec<Check> {
    let users = env.users();
    let mut out = Vec::new();
    let cfg = match Config::load(config_path) {
        Ok(c) => {
            out.push(check(
                Status::Pass,
                "config",
                format!("{} is valid", config_path.display()),
            ));
            c
        }
        Err(e) => {
            out.push(check(Status::Fail, "config", e.to_string()));
            return out;
        }
    };
    if let Some(p) = pool
        && !cfg.pools.contains_key(p)
    {
        out.push(check(
            Status::Fail,
            "pool",
            format!("no pool named {p:?} in the config"),
        ));
        return out;
    }
    out.push(disk_check(&cfg.state_dir));
    out.push(service_check(env));
    let platform = match dist::current_platform() {
        Ok(p) => {
            out.push(check(Status::Pass, "platform", p));
            Some(p)
        }
        Err(e) => {
            out.push(check(Status::Fail, "platform", e.to_string()));
            None
        }
    };
    let host_id = if cfg.host_id == "auto" {
        "000000".to_owned()
    } else {
        cfg.host_id.clone()
    };
    let plans = match cfg.plan(&host_id, users) {
        Ok(p) => p,
        Err(problems) => {
            for p in problems {
                out.push(check(Status::Fail, "plan", p));
            }
            return out;
        }
    };
    // The checked pools whose jobs would run Apple's git shim, each with
    // the developer folder its env names, if it names one.
    let shim_pools: Vec<(&str, Option<&str>)> = plans
        .iter()
        .filter(|p| pool.is_none_or(|want| p.spec.name == want))
        .filter_map(|p| Some((p.spec.name.as_str(), p.spec.slots.first()?)))
        .filter(|(_, slot)| {
            let path = slot.env.get("PATH").map_or("", String::as_str);
            env.find_tool("git", path).as_deref() == Some(Path::new(APPLE_GIT))
        })
        .map(|(name, slot)| (name, slot.env.get("DEVELOPER_DIR").map(String::as_str)))
        .collect();
    out.extend(developer_tools_checks(
        env.developer_dir(),
        &shim_pools,
        Path::new(COMMAND_LINE_TOOLS),
    ));
    // Every pool's job user: any of them could have replaced a tool doctor runs.
    let job_users: Vec<(u32, u32)> = plans
        .iter()
        .filter_map(|p| p.spec.slots.first().and_then(|s| s.run_as))
        .collect();
    let mut release_checked = false;
    for plan in plans
        .iter()
        .filter(|p| pool.is_none_or(|want| p.spec.name == want))
    {
        let name = &plan.spec.name;
        let Some(client) = token_checks(&cfg, plan, &mut out) else {
            continue;
        };
        if !release_checked {
            if let Some(platform) = platform {
                out.push(release_check(&client, &cfg, platform).await);
            }
            release_checked = true;
        }
        github_checks(&client, plan, &mut out).await;
        out.push(user_check(name, plan, &cfg, users));
        out.extend(tool_checks(name, plan, env));
        out.extend(lfs_check(name, plan, &job_users, env));
    }
    out
}

/// The name of the check on the binary the service runs.
pub const SERVICE_BINARY: &str = "service binary";
/// In that check's detail when someone other than root could change the
/// binary. `aule init` then doesn't default to starting the service.
pub const ROOT_RISK: &str = "whoever can change it gets root";
/// In that check's detail when the definition doesn't name aulë's binary
/// by its path, so nothing could be checked. `aule init` treats it the same.
pub const UNVERIFIED: &str = "doctor can't tell which aule it runs";

/// The binary the service runs (SPEC §6). It runs as root, so doctor says
/// if anyone else could change it. It also warns if it isn't this binary:
/// after an upgrade the service may still run an old copy.
fn service_check(env: &dyn Env) -> Check {
    let what = SERVICE_BINARY;
    let bin = match env.service_binary() {
        Ok(Some(b)) => b,
        Ok(None) => {
            return check(
                Status::Warn,
                what,
                "aulë's service isn't installed; `sudo aule init` installs it",
            );
        }
        Err(e) => {
            return check(
                Status::Warn,
                what,
                format!("can't tell which binary the service runs: {e}"),
            );
        }
    };
    let shown = bin.display();
    if !bin.is_absolute() {
        // systemd looks a bare name up itself when it starts the service.
        return check(
            Status::Warn,
            what,
            format!(
                "the service starts {shown} by name, so {UNVERIFIED} or whether only root \
                 can change it; put the full path in its definition"
            ),
        );
    }
    match std::fs::metadata(&bin) {
        Ok(m) if m.is_file() => {}
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            // Such as a folder a non-root admin can't look into.
            return check(Status::Warn, what, format!("can't check {shown}: {e}"));
        }
        _ => {
            return check(
                Status::Fail,
                what,
                format!(
                    "the service runs {shown}, which isn't a file. Install aule there, or \
                     remove the service's definition ({}) and run `sudo aule init` again",
                    crate::service::DEFINITION_HINT
                ),
            );
        }
    }
    // A failure: whoever can change that file runs as root at the next
    // start. `aule init --repair` moves a service that runs aule by its
    // full path to a copy only root can change.
    if let Some(why) = env.not_root_only(&bin) {
        let named_aule = bin.file_name() == Some(std::ffi::OsStr::new("aule"));
        // init --repair is the fix only where init can act: it moves a
        // service to its copy, unless the copy's folder isn't root's either
        // or the service already runs from there.
        let by_hand = "Don't copy that file. Install a build you trust where only root can \
                       change it, and point the service at that";
        let fix = match env.current_exe() {
            Ok(exe) if named_aule && bin != env.root_copy() => match env.copy_blocked() {
                None => format!(
                    "`sudo {} init --repair` offers a copy only root can change and points \
                     the service at it. Don't copy that file by hand unless you trust it",
                    sh_quote(&exe)
                ),
                Some(blocked) => format!(
                    "aule init would copy aulë to {}, but {blocked}. Make that root's alone \
                     and run `sudo {} init --repair`, or: {by_hand}",
                    env.root_copy().display(),
                    sh_quote(&exe)
                ),
            },
            _ => by_hand.to_owned(),
        };
        return check(
            Status::Fail,
            what,
            format!("the service runs {shown} as root, but {why}: {ROOT_RISK}. {fix}"),
        );
    }
    // A wrapper (nice, env, a shell) starts aulë: its own file says nothing
    // about aulë's, and no fix below may name it as a place to install to.
    if bin.file_name() != Some(std::ffi::OsStr::new("aule")) {
        return check(
            Status::Warn,
            what,
            format!("the service starts {shown}, not aule directly, so {UNVERIFIED}"),
        );
    }
    same_as_this_check(env, &bin)
}

/// Whether the service's binary `bin`, which only root can change, is the
/// one running doctor.
fn same_as_this_check(env: &dyn Env, bin: &Path) -> Check {
    let what = SERVICE_BINARY;
    let shown = bin.display();
    let exe = match env.current_exe().and_then(std::fs::canonicalize) {
        Ok(e) => e,
        Err(e) => {
            return check(
                Status::Warn,
                what,
                format!("{shown} is root-only, but this aule's own path is unknown: {e}"),
            );
        }
    };
    if std::fs::canonicalize(bin).is_ok_and(|real| real == exe) {
        return check(
            Status::Pass,
            what,
            format!("{shown}, only root can change it"),
        );
    }
    match same_contents(bin, &exe) {
        Ok(true) => check(
            Status::Pass,
            what,
            format!("{shown}, only root can change it, same as this aule"),
        ),
        // The fix names this binary by its full path: plain `aule` under
        // sudo would find the old copy first.
        Ok(false) => {
            let caution = env.not_root_only(&exe).map_or_else(String::new, |why| {
                format!(" ({why}, so check it is the build you mean first)")
            });
            check(
                Status::Warn,
                what,
                format!(
                    "the service runs {shown}, which differs from this aule ({this}). If this \
                     one is newer{caution}: {fix}",
                    this = exe.display(),
                    fix = differs_fix(&exe, bin, !caution.is_empty() && bin == env.root_copy()),
                ),
            )
        }
        Err(e) => check(
            Status::Warn,
            what,
            format!("can't compare {shown} with this aule: {e}"),
        ),
    }
}

/// `path` as one word of a shell command: as it is if it is plain,
/// otherwise in single quotes.
pub(crate) fn sh_quote(path: &Path) -> String {
    let p = path.to_string_lossy();
    if !p.is_empty()
        && p.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._+-@".contains(c))
    {
        p.into_owned()
    } else {
        format!("'{}'", p.replace('\'', "'\\''"))
    }
}

/// Whether two files hold the same bytes.
/// The command that puts this aule (`exe`) where the service runs it
/// (`bin`). When that is init's root-owned copy and this aule isn't root's
/// alone (a Homebrew install after an upgrade), `init --repair` does it and
/// restarts; otherwise a plain copy.
fn differs_fix(exe: &Path, bin: &Path, repair: bool) -> String {
    if repair {
        format!("sudo {} init --repair", sh_quote(exe))
    } else {
        format!(
            "sudo install -o root -m 755 {} {}, then {}",
            sh_quote(exe),
            sh_quote(bin),
            crate::service::RESTART_COMMAND
        )
    }
}

fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
    use sha2::{Digest, Sha256};
    let hash = |p: &Path| -> std::io::Result<_> {
        let mut h = Sha256::new();
        std::io::copy(&mut std::fs::File::open(p)?, &mut h)?;
        Ok(h.finalize())
    };
    if std::fs::metadata(a)?.len() != std::fs::metadata(b)?.len() {
        return Ok(false);
    }
    Ok(hash(a)? == hash(b)?)
}

/// Token file checks. Returns a client if the file gave a token.
fn token_checks(cfg: &Config, plan: &PoolPlan, out: &mut Vec<Check>) -> Option<Client> {
    let what = format!("{}: token file", plan.spec.name);
    let path = &plan.token_file;
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            out.push(check(
                Status::Fail,
                what,
                format!("{}: {e}", path.display()),
            ));
            return None;
        }
    };
    let mode = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777;
    let token = match std::fs::read_to_string(path) {
        Ok(t) if !t.trim().is_empty() => t.trim().to_owned(),
        Ok(_) => {
            out.push(check(
                Status::Fail,
                what,
                format!("{} is empty", path.display()),
            ));
            return None;
        }
        Err(e) => {
            out.push(check(
                Status::Fail,
                what,
                format!("can't read {}: {e}", path.display()),
            ));
            return None;
        }
    };
    if mode & 0o077 == 0 {
        out.push(check(
            Status::Pass,
            what,
            format!("{} (mode {mode:o})", path.display()),
        ));
    } else {
        out.push(check(
            Status::Fail,
            what,
            format!(
                "{} is mode {mode:o}; other users can read it, chmod 600",
                path.display()
            ),
        ));
    }
    Client::with_base(&cfg.api_url, Secret::new(token)).ok()
}

async fn github_checks(client: &Client, plan: &PoolPlan, out: &mut Vec<Check>) {
    let name = &plan.spec.name;
    match client.token_info().await {
        Ok(info) => {
            let mut detail = format!("{} ({:?})", info.login, info.kind);
            let mut status = Status::Pass;
            if info.kind == TokenKind::Classic {
                let need = match plan.spec.scope {
                    Scope::Org(_) => "admin:org",
                    Scope::Repo { .. } => "repo",
                };
                let _ = write!(detail, ", scopes {}", info.scopes.join(", "));
                if !info.scopes.iter().any(|s| s == need) {
                    status = Status::Fail;
                    let _ = write!(detail, "; needs {need} to manage runners");
                }
            }
            if let Some(exp) = &info.expires {
                let _ = write!(detail, ", expires {exp}");
            }
            out.push(check(status, format!("{name}: token"), detail));
        }
        Err(e) => {
            out.push(check(Status::Fail, format!("{name}: token"), e.to_string()));
            return;
        }
    }
    let scope_desc = match &plan.spec.scope {
        Scope::Org(o) => format!("org {o}"),
        Scope::Repo { owner, repo } => format!("repo {owner}/{repo}"),
    };
    match client.list_runners(&plan.spec.scope).await {
        Ok(rs) => out.push(check(
            Status::Pass,
            format!("{name}: runners"),
            format!(
                "can manage runners in {scope_desc} ({} registered)",
                rs.len()
            ),
        )),
        Err(e) => out.push(check(
            Status::Fail,
            format!("{name}: runners"),
            format!("{scope_desc}: {e}"),
        )),
    }
    if let Scope::Org(org) = &plan.spec.scope {
        let what = format!("{name}: runner group");
        match client.list_runner_groups(org).await {
            Ok(groups) => match groups
                .iter()
                .find(|g| g.name.eq_ignore_ascii_case(&plan.runner_group))
            {
                Some(g) if g.visibility == "all" => {
                    out.push(check(
                        Status::Pass,
                        what,
                        format!("{:?} (id {}), all repositories", g.name, g.id),
                    ));
                }
                Some(g) => out.push(check(
                    Status::Warn,
                    what,
                    format!(
                        "{:?} (id {}) is limited to {} repositories",
                        g.name, g.id, g.visibility
                    ),
                )),
                None => out.push(check(
                    Status::Fail,
                    what,
                    format!(
                        "{org} has no group {:?} (it has: {})",
                        plan.runner_group,
                        groups
                            .iter()
                            .map(|g| g.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )),
            },
            Err(e) => out.push(check(Status::Fail, what, e.to_string())),
        }
    }
}

async fn release_check(client: &Client, cfg: &Config, platform: &str) -> Check {
    let rel = match cfg.version_policy() {
        crate::supervisor::VersionPolicy::Latest => client.latest_runner_release().await,
        crate::supervisor::VersionPolicy::Pinned(v) => client.runner_release(&v).await,
    };
    match rel {
        Ok(r) if r.sha256.contains_key(platform) => check(
            Status::Pass,
            "runner release",
            format!("{} for {platform}, checksum published", r.version),
        ),
        Ok(r) => check(
            Status::Fail,
            "runner release",
            format!("{} publishes no checksum for {platform}", r.version),
        ),
        Err(e) => check(Status::Fail, "runner release", e.to_string()),
    }
}

fn user_check(pool: &str, plan: &PoolPlan, cfg: &Config, users: &dyn UserDb) -> Check {
    let what = format!("{pool}: job user");
    if cfg.pools[pool].user.is_none() {
        return check(
            Status::Warn,
            what,
            format!(
                "no `user` set: jobs run as aulë's own user ({})",
                plan.user.name
            ),
        );
    }
    // The account as it is, not as planned: a pool's `group` replaces the
    // gid jobs run with, and is judged separately below.
    let account = users
        .lookup(&plan.user.name)
        .unwrap_or_else(|| plan.user.clone());
    let own = user_privileges(&what, &account, |g| users.group(g));
    match &cfg.pools[pool].group {
        Some(g) if own.status != Status::Fail && PRIVILEGED_GROUPS.contains(&g.as_str()) => check(
            Status::Warn,
            what,
            format!(
                "{}; jobs run with group {g}, which is root-equivalent (set by `group` in the config)",
                own.detail
            ),
        ),
        Some(g) if own.status != Status::Fail => check(
            Status::Pass,
            what,
            format!("{}; jobs run with group {g}", own.detail),
        ),
        _ => own,
    }
}

/// Fails a job user that is root or in a group that grants root.
fn user_privileges(
    what: &str,
    user: &JobUser,
    group: impl Fn(&str) -> Option<(u32, Vec<String>)>,
) -> Check {
    if user.uid == 0 {
        return check(Status::Fail, what, format!("{} is root", user.name));
    }
    let bad: Vec<&str> = PRIVILEGED_GROUPS
        .iter()
        .copied()
        .filter(|g| {
            group(g).is_some_and(|(gid, members)| gid == user.gid || members.contains(&user.name))
        })
        .collect();
    if bad.is_empty() {
        check(
            Status::Pass,
            what,
            format!("{} (uid {}), no privileged groups", user.name, user.uid),
        )
    } else {
        check(
            Status::Fail,
            what,
            format!("{} is in {}, which grants root", user.name, bad.join(", ")),
        )
    }
}

fn tool_checks(pool: &str, plan: &PoolPlan, env: &dyn Env) -> Vec<Check> {
    let Some(slot) = plan.spec.slots.first() else {
        return vec![];
    };
    let path = slot.env.get("PATH").cloned().unwrap_or_default();
    plan.require_tools
        .iter()
        .map(|tool| match env.find_tool(tool, &path) {
            Some(p) => check(
                Status::Pass,
                format!("{pool}: tool {tool}"),
                p.display().to_string(),
            ),
            None => check(
                Status::Fail,
                format!("{pool}: tool {tool}"),
                format!("not on the slot PATH ({path})"),
            ),
        })
        .collect()
}

/// Git LFS works only with its filter in the git config jobs see (what
/// `git lfs install` writes). Without it, `git lfs pull` downloads the
/// objects but leaves pointer files in the checkout, and a fresh workspace
/// every job means nothing left over hides that. Debian's and Ubuntu's
/// git-lfs package sets the filter system-wide; Homebrew's doesn't.
/// Checked when git-lfs is on the slot PATH: a failure if the pool requires
/// it, a warning if not.
///
/// Nothing runs as the job user. doctor runs as root in an admin's
/// terminal, and any process of the job user's could be taken over by a
/// job (ptrace) and type into it. So git runs as doctor's own user and
/// reads only the system and command-line scopes, which the admin controls,
/// and only if the job user couldn't have replaced that git. The job user's
/// own (global) config is read as a file.
fn lfs_check(
    pool: &str,
    plan: &PoolPlan,
    job_users: &[(u32, u32)],
    env: &dyn Env,
) -> Option<Check> {
    let slot = plan.spec.slots.first()?;
    let required = plan.require_tools.iter().any(|t| t == "git-lfs");
    lfs_filter_check(
        pool,
        &plan.user.name,
        &slot.env,
        slot.run_as,
        job_users,
        required,
        env,
    )
}

const LFS_KEY: &str = "filter.lfs.process";

fn lfs_filter_check(
    pool: &str,
    user: &str,
    slot_env: &BTreeMap<String, String>,
    run_as: Option<(u32, u32)>,
    job_users: &[(u32, u32)],
    required: bool,
    env: &dyn Env,
) -> Option<Check> {
    let path = slot_env.get("PATH").map_or("", String::as_str);
    env.find_tool("git-lfs", path)?;
    let git = env.find_tool("git", path)?;
    let what = format!("{pool}: git lfs filter");
    // What's shown of a value: `git lfs install` writes 22 characters, and
    // one in the job user's own file could be anything up to 1 MiB.
    let short = |v: &str| -> String {
        let mut out: String = v.chars().take(100).collect();
        if v.chars().nth(100).is_some() {
            out.push('…');
        }
        out
    };
    let pass = |v: String| {
        Some(check(
            Status::Pass,
            &what,
            format!("{user}'s git has it ({v})"),
        ))
    };

    // The job user's own config: ~/.gitconfig and $XDG_CONFIG_HOME/git/config,
    // unless the pool points jobs' git at another file instead.
    let mut problems = Vec::new();
    if let Some(global) = slot_env.get("GIT_CONFIG_GLOBAL") {
        problems.push(format!(
            "the pool sets GIT_CONFIG_GLOBAL={global}, which doctor doesn't read"
        ));
    } else if let Some(home) = slot_env.get("HOME") {
        let home = Path::new(home);
        let xdg = slot_env.get("XDG_CONFIG_HOME").map_or_else(
            || (home, ".config/git/config"),
            |x| (Path::new(x), "git/config"),
        );
        for (base, rel) in [(home, ".gitconfig"), xdg] {
            match read_config_file(base, rel, run_as.map(|(uid, _)| uid)) {
                Ok(Some(text)) => {
                    if let Some(v) = lfs_process_in(&text) {
                        return pass(format!("file:{} {}", base.join(rel).display(), short(&v)));
                    }
                }
                Ok(None) => {}
                Err(e) => problems.push(e),
            }
        }
    }

    // The system and command-line scopes, through a git no pool's job user
    // could have replaced (one running as doctor's own user is no boundary),
    // run from the path that was checked.
    let me = nix::unistd::geteuid().as_raw();
    let mut checked =
        std::fs::canonicalize(&git).map_err(|e| format!("can't resolve {}: {e}", git.display()));
    for &(uid, gid) in run_as.iter().chain(job_users).filter(|(uid, _)| *uid != me) {
        checked = checked.and_then(|_| resolve_unreplaceable(&git, uid, gid));
    }
    match checked.and_then(|real| env.git_config(&real, slot_env, LFS_KEY)) {
        Ok(Some(v)) => return pass(short(&v)),
        Ok(None) => {}
        Err(e) => problems.push(e),
    }

    Some(if problems.is_empty() {
        // init sets it for pools that require git-lfs, in the system config
        // of the git on the default PATH: its fix only for that case.
        let default = crate::config::DEFAULT_PATH;
        let init_sets_it = required
            && env.find_tool("git", default).as_ref() == Some(&git)
            && env.find_tool("git-lfs", default).is_some()
            && !slot_env.contains_key("GIT_CONFIG_SYSTEM")
            && !slot_env.contains_key("GIT_CONFIG_NOSYSTEM");
        let by_hand = if env.not_root_only(&git).is_none() {
            "sudo git lfs install --system"
        } else {
            "git lfs install --system, as the user who owns that git"
        };
        let fix = match env.current_exe() {
            Ok(exe) if init_sets_it => format!(
                "`sudo {} init --repair` sets it for every user, or by hand: {by_hand}",
                sh_quote(&exe)
            ),
            _ => format!("set it for every user with: {by_hand}"),
        };
        check(
            if required { Status::Fail } else { Status::Warn },
            what,
            format!(
                "{user}'s git has no LFS filter, so `git lfs pull` leaves pointer files \
                 in place of LFS files; {fix}"
            ),
        )
    } else {
        check(
            Status::Warn,
            what,
            format!(
                "can't tell whether {user}'s git has it: {}",
                problems.join("; ")
            ),
        )
    })
}

/// The value of `process` in a `[filter "lfs"]` section, as
/// `git lfs install` writes it. Includes aren't followed.
fn lfs_process_in(text: &str) -> Option<String> {
    let mut in_lfs = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            let header: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            in_lfs = header.eq_ignore_ascii_case("[filter\"lfs\"]");
            continue;
        }
        if !in_lfs {
            continue;
        }
        if let Some((k, v)) = line.split_once('=')
            && k.trim().eq_ignore_ascii_case("process")
        {
            let v = v.split(['#', ';']).next().unwrap_or("").trim();
            if !v.is_empty() {
                return Some(v.to_owned());
            }
        }
    }
    None
}

/// A file descriptor, closed when dropped.
struct Fd(std::os::fd::RawFd);

impl Drop for Fd {
    fn drop(&mut self) {
        let _ = nix::unistd::close(self.0);
    }
}

/// A git config file of the job user's, `rel` under `base`, read as root
/// without letting a job choose what root opens. It walks from the real
/// folder above `base` by file descriptor, so nothing can be swapped
/// between a check and an open: `base` and every folder in `rel` with
/// `O_NOFOLLOW | O_DIRECTORY`, then the file with `O_NOFOLLOW |
/// O_NONBLOCK` (a FIFO can't hold doctor). Only a regular file is read, at
/// most 1 MiB, and only if `owner` (the job user, when there is one) owns
/// it: not a system file, and not a hard link to root's. `Ok(None)` when
/// there's no such file.
fn read_config_file(base: &Path, rel: &str, owner: Option<u32>) -> Result<Option<String>, String> {
    use nix::errno::Errno;
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::{Mode, SFlag, fstat};
    let shown = base.join(rel);
    let gone = |e: Errno| matches!(e, Errno::ENOENT);
    let refused = |p: &Path, e: Errno| match e {
        Errno::ELOOP | Errno::ENOTDIR | Errno::EMLINK => {
            format!("{} is a link or not a folder; not followed", p.display())
        }
        e => format!("{}: {e}", p.display()),
    };
    let (Some(base_name), Some(above)) = (base.file_name(), base.parent()) else {
        return Err(format!("{} has no folder above it", base.display()));
    };
    let above = match std::fs::canonicalize(above) {
        Ok(p) => p,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", above.display())),
    };
    let folder = OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut dir = match openat(None, &above, folder, Mode::empty()) {
        Ok(fd) => Fd(fd),
        Err(e) => return Err(refused(&above, e)),
    };
    let rel_path = Path::new(rel);
    let Some(file_name) = rel_path.file_name() else {
        return Err(format!("{rel} names no file"));
    };
    let mut walked = above.clone();
    let folders = std::iter::once(base_name).chain(
        rel_path
            .parent()
            .into_iter()
            .flat_map(Path::iter)
            .filter(|c| !c.is_empty()),
    );
    for part in folders {
        walked.push(part);
        dir = match openat(Some(dir.0), part, folder, Mode::empty()) {
            Ok(fd) => Fd(fd),
            Err(e) if gone(e) => return Ok(None),
            Err(e) => return Err(refused(&walked, e)),
        };
    }
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = match openat(Some(dir.0), file_name, flags, Mode::empty()) {
        Ok(fd) => Fd(fd),
        Err(e) if gone(e) => return Ok(None),
        Err(e) => return Err(refused(&shown, e)),
    };
    let st = fstat(file.0).map_err(|e| format!("{}: {e}", shown.display()))?;
    if SFlag::from_bits_truncate(st.st_mode) & SFlag::S_IFMT != SFlag::S_IFREG {
        return Err(format!("{} isn't a regular file", shown.display()));
    }
    if let Some(uid) = owner
        && st.st_uid != uid
    {
        return Err(format!(
            "{} belongs to uid {}, not the job user; not read",
            shown.display(),
            st.st_uid
        ));
    }
    let mut bytes = Vec::new();
    let mut buf = [0u8; 8192];
    while bytes.len() < 1 << 20 {
        match nix::unistd::read(file.0, &mut buf) {
            Ok(0) => break,
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(Errno::EINTR) => {}
            Err(e) => return Err(format!("{}: {e}", shown.display())),
        }
    }
    bytes.truncate(1 << 20);
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// The environment for the git doctor runs: the system PATH, not the
/// slot's (a `path_prepend` folder can be the job user's), and from the
/// slot only what picks the system and command-line scopes, which the
/// pool's config sets.
fn scope_env(slot: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = slot
        .iter()
        .filter(|(k, _)| {
            matches!(
                k.as_str(),
                "GIT_CONFIG_SYSTEM"
                    | "GIT_CONFIG_NOSYSTEM"
                    | "GIT_CONFIG_COUNT"
                    | "GIT_CONFIG_PARAMETERS"
                    | "LANG"
            ) || k.starts_with("GIT_CONFIG_KEY_")
                || k.starts_with("GIT_CONFIG_VALUE_")
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    env.insert("PATH".into(), crate::config::DEFAULT_PATH.into());
    env
}

/// A home folder that doesn't exist, for the git doctor runs.
const NO_HOME: &str = "/nonexistent/aule-doctor";

/// How long `git config` may take before doctor gives up on it.
const GIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

fn git_config(
    git: &Path,
    env: &BTreeMap<String, String>,
    key: &str,
) -> Result<Option<String>, String> {
    git_config_within(git, env, key, GIT_TIMEOUT)
}

fn git_config_within(
    git: &Path,
    env: &BTreeMap<String, String>,
    key: &str,
    timeout: std::time::Duration,
) -> Result<Option<String>, String> {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let mut cmd = std::process::Command::new(git);
    cmd.args(["config", "--show-origin", "--get", key])
        .env_clear()
        .envs(scope_env(env))
        // The job user's own config is read as a file instead (above). git
        // before 2.32 ignores GIT_CONFIG_GLOBAL, so give it no home either.
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("HOME", NO_HOME)
        .env("XDG_CONFIG_HOME", NO_HOME)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so whatever it starts can be killed too.
        .process_group(0);
    let mut child = cmd.spawn().map_err(|e| format!("{}: {e}", git.display()))?;
    let group = i32::try_from(child.id())
        .ok()
        .map(nix::unistd::Pid::from_raw);
    let kill_group = || {
        if let Some(g) = group {
            let _ = nix::sys::signal::killpg(g, nix::sys::signal::Signal::SIGKILL);
        }
    };
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) | Err(_) => {
                kill_group();
                let _ = child.wait();
                return Err(format!("{} config took over {timeout:?}", git.display()));
            }
        }
    }
    // Anything it left running could hold the pipes open; reading them
    // would then wait for it.
    kill_group();
    let out = child
        .wait_with_output()
        .map_err(|e| format!("{}: {e}", git.display()))?;
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    match out.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .replace('\t', " "),
        )),
        // `git config --get` exits 1, silently, for a key that isn't set. A
        // git that can't run at all (macOS's /usr/bin/git without developer
        // tools) also exits 1, but says why.
        Some(1) if stderr.is_empty() => Ok(None),
        _ => Err(format!("{} config: {stderr}", git.display())),
    }
}

/// The file `path` resolves to, if the job user (`uid`, running with group
/// `gid`) couldn't have replaced it: not if the job user owns the file, a
/// link on the way to it or a folder above any of them, or can write to one
/// through a group it's in or as anyone (a sticky folder excepted). Fails
/// closed: anything it can't resolve or look at is an error.
fn resolve_unreplaceable(path: &Path, uid: u32, gid: u32) -> Result<PathBuf, String> {
    let name = nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(uid))
        .ok()
        .flatten();
    let in_group = |g: u32| {
        g == gid
            || name.as_ref().is_some_and(|u| {
                u.gid.as_raw() == g
                    || nix::unistd::Group::from_gid(nix::unistd::Gid::from_raw(g))
                        .ok()
                        .flatten()
                        .is_some_and(|grp| grp.mem.contains(&u.name))
            })
    };
    resolve_unreplaceable_by(path, uid, &in_group)
}

/// [`resolve_unreplaceable`] with the job user's group membership given.
fn resolve_unreplaceable_by(
    path: &Path,
    uid: u32,
    in_group: &dyn Fn(u32) -> bool,
) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt;
    let unsafe_entry = |p: &Path| -> Option<String> {
        let m = match std::fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) => return Some(format!("can't check {}: {e}", p.display())),
        };
        if m.uid() == uid {
            return Some(format!("the job user owns {}", p.display()));
        }
        // A symlink's own mode means nothing. In a sticky folder (/tmp) only
        // an entry's owner can replace it, and the owner was checked above.
        if m.file_type().is_symlink() || (m.is_dir() && m.mode() & 0o1000 != 0) {
            return None;
        }
        if m.mode() & 0o002 != 0 {
            return Some(format!("anyone can write to {}", p.display()));
        }
        if m.mode() & 0o020 != 0 && in_group(m.gid()) {
            return Some(format!("the job user's group can write to {}", p.display()));
        }
        None
    };
    // Follow the links one at a time. For every hop, check it, the folders
    // above it, and the folders its parent really is (a folder on the way
    // may itself be a link). The file finally run is the resolved one, so
    // nothing is followed again at exec.
    if !path.is_absolute() {
        return Err(format!("{} isn't an absolute path", path.display()));
    }
    let mut hop = path.to_path_buf();
    for _ in 0..40 {
        let parent = hop.parent().unwrap_or(Path::new("/"));
        let real_parent = std::fs::canonicalize(parent)
            .map_err(|e| format!("can't resolve {}: {e}", parent.display()))?;
        for p in hop
            .ancestors()
            .chain(real_parent.ancestors())
            .filter(|p| !p.as_os_str().is_empty())
        {
            if let Some(why) = unsafe_entry(p) {
                return Err(why);
            }
        }
        let Ok(target) = std::fs::read_link(&hop) else {
            // Not a link: the file itself was checked as the first of
            // `hop.ancestors()`.
            return Ok(real_parent.join(hop.file_name().unwrap_or_default()));
        };
        hop = real_parent.join(target);
    }
    Err(format!("{}: too many links", path.display()))
}

fn find_in_path(tool: &str, path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    path.split(':').map(|d| Path::new(d).join(tool)).find(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
}

/// Apple's shim for git: it runs the git of the selected developer folder.
const APPLE_GIT: &str = "/usr/bin/git";

const COMMAND_LINE_TOOLS: &str = "/Library/Developer/CommandLineTools";

/// The developer folder Apple's shims use when no `DEVELOPER_DIR` is set:
/// the one `xcode-select` selected (a link it keeps), or, when nothing is
/// selected, the first of the default places that is there. No process is
/// run: without developer tools, `xcode-select -p` and the shims
/// themselves can open an install dialog. `None` off macOS.
#[must_use]
pub fn developer_dir() -> Option<Result<PathBuf, String>> {
    cfg!(target_os = "macos").then(|| {
        selected_developer_dir(std::fs::canonicalize("/var/db/xcode_select_link"), |p| {
            p.is_dir()
        })
    })
}

/// [`developer_dir`], from what reading the link gave and a test for
/// folders that are there.
fn selected_developer_dir(
    link: std::io::Result<PathBuf>,
    is_dir: impl Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    match link {
        Ok(dir) => Ok(dir),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => [
            "/Applications/Xcode.app/Contents/Developer",
            COMMAND_LINE_TOOLS,
        ]
        .into_iter()
        .map(Path::new)
        .find(|p| is_dir(p))
        .map(Path::to_path_buf)
        .ok_or_else(|| "no Xcode or Command Line Tools are installed".to_owned()),
        Err(e) => Err(format!(
            "can't read which developer tools are selected: {e}"
        )),
    }
}

/// macOS: `/usr/bin/git`, `/usr/bin/cc` and the like are shims that run
/// the tools of a developer folder: the pool's `DEVELOPER_DIR` if its env
/// sets one, else the system's (`system`, from `Env::developer_dir`).
/// Without a git there the shim only prints how to install the tools, so
/// a job's first `git` fails.
///
/// `shim_pools`: the pools whose git is that shim, with their
/// `DEVELOPER_DIR`. One check for the system's folder (a failure if such a
/// pool relies on it, a warning if none does) and one for each pool that
/// names its own. `clt`: where the Command Line Tools go.
fn developer_tools_checks(
    system: Option<Result<PathBuf, String>>,
    shim_pools: &[(&str, Option<&str>)],
    clt: &Path,
) -> Vec<Check> {
    let Some(system) = system else {
        return vec![];
    };
    let has_git = |dir: &Path| dir.join("usr/bin/git").is_file();
    let mut out = Vec::new();

    let what = "developer tools";
    let relies = shim_pools.iter().any(|(_, own)| own.is_none());
    let missing = |why: String| {
        let fix = if has_git(clt) {
            format!(
                "select the Command Line Tools with `sudo xcode-select -s {}`",
                clt.display()
            )
        } else {
            "install the Command Line Tools with `xcode-select --install` at the Mac's \
             screen, or select an installed Xcode with `sudo xcode-select -s <Xcode.app>`"
                .to_owned()
        };
        if relies {
            check(
                Status::Fail,
                what,
                format!("{why}, so {APPLE_GIT}, which a pool's jobs use, is only a stub: {fix}"),
            )
        } else {
            check(
                Status::Warn,
                what,
                format!(
                    "{why}, so Apple's tools in /usr/bin (git, cc, make) are only stubs: {fix}"
                ),
            )
        }
    };
    out.push(match system {
        Ok(dir) if has_git(&dir) => check(Status::Pass, what, dir.display().to_string()),
        Ok(dir) => missing(format!("{} is selected but has no git", dir.display())),
        Err(why) => missing(why),
    });

    for (pool, own) in shim_pools {
        let Some(own) = own else { continue };
        let what = format!("{pool}: developer tools");
        // DEVELOPER_DIR may name the Xcode.app itself.
        let dir = [
            Path::new(own).join("Contents/Developer"),
            PathBuf::from(own),
        ]
        .into_iter()
        .find(|d| has_git(d));
        out.push(match dir {
            Some(dir) => check(
                Status::Pass,
                what,
                format!("{} (the pool's DEVELOPER_DIR)", dir.display()),
            ),
            None => check(
                Status::Fail,
                what,
                format!(
                    "the pool's env sets DEVELOPER_DIR={own}, which has no git, so \
                     {APPLE_GIT} is only a stub for its jobs: point it at an installed \
                     Xcode or at {}, or remove it",
                    clt.display()
                ),
            ),
        });
    }
    out
}

fn disk_check(state_dir: &Path) -> Check {
    let mut dir = state_dir;
    while !dir.exists() {
        match dir.parent() {
            Some(p) => dir = p,
            None => break,
        }
    }
    match nix::sys::statvfs::statvfs(dir) {
        Ok(s) => {
            // The field types differ by OS (u64 on Linux, u32 blocks on macOS).
            #[allow(clippy::useless_conversion)]
            let free = u64::from(s.blocks_available()) * u64::from(s.fragment_size());
            let gib = free / (1 << 30);
            let status = match gib {
                0..=1 => Status::Fail,
                2..=9 => Status::Warn,
                _ => Status::Pass,
            };
            check(
                status,
                "disk",
                format!("{gib} GiB free for {}", state_dir.display()),
            )
        }
        Err(e) => check(
            Status::Warn,
            "disk",
            format!("can't check free space at {}: {e}", dir.display()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine whose service runs `bin`, checked by an aule at `exe`.
    struct ServiceEnv {
        bin: Result<Option<PathBuf>, String>,
        exe: PathBuf,
        not_root_only: Option<String>,
        /// Why the binary running doctor isn't root-only, if it isn't.
        exe_not_root_only: Option<String>,
        /// Where init's root-owned copy is on this machine, if not the usual place.
        root_copy: Option<PathBuf>,
        /// Why init can't make that copy, if it can't.
        copy_blocked: Option<String>,
    }

    impl Env for ServiceEnv {
        fn users(&self) -> &dyn UserDb {
            &SystemUsers
        }
        fn service_binary(&self) -> Result<Option<PathBuf>, String> {
            self.bin.clone()
        }
        fn current_exe(&self) -> std::io::Result<PathBuf> {
            Ok(self.exe.clone())
        }
        fn copy_blocked(&self) -> Option<String> {
            self.copy_blocked.clone()
        }
        fn root_copy(&self) -> PathBuf {
            self.root_copy
                .clone()
                .unwrap_or_else(|| PathBuf::from(crate::service::ROOT_COPY))
        }
        fn not_root_only(&self, exe: &Path) -> Option<String> {
            let this = std::fs::canonicalize(&self.exe).unwrap_or_else(|_| self.exe.clone());
            if exe == this && self.bin.as_ref().is_ok_and(|b| b.as_deref() != Some(exe)) {
                self.exe_not_root_only.clone()
            } else {
                self.not_root_only.clone()
            }
        }
    }

    fn service(bin: &Path, exe: &Path, not_root_only: Option<&str>) -> Check {
        service_check(&ServiceEnv {
            bin: Ok(Some(bin.to_path_buf())),
            exe: exe.to_path_buf(),
            not_root_only: not_root_only.map(str::to_owned),
            exe_not_root_only: None,
            root_copy: None,
            copy_blocked: None,
        })
    }

    #[test]
    fn the_service_binary_must_be_root_only_and_should_be_this_one() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["installed", "same", "newer"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        let (bin, same, newer) = (
            dir.path().join("installed/aule"),
            dir.path().join("same/aule"),
            dir.path().join("newer/aule"),
        );
        std::fs::write(&bin, "aule 1").unwrap();
        std::fs::write(&same, "aule 1").unwrap();
        std::fs::write(&newer, "aule 2").unwrap();

        // The service's own binary runs doctor.
        let c = service(&bin, &bin, None);
        assert_eq!(c.status, Status::Pass, "{c}");
        // Reached through a link, it is still the same file.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&bin, &link).unwrap();
        let c = service(&bin, &link, None);
        assert_eq!(c.status, Status::Pass, "{c}");
        assert!(!c.detail.contains("same as"), "{c}");
        // Another copy with the same bytes.
        let c = service(&bin, &same, None);
        assert_eq!(c.status, Status::Pass, "{c}");
        assert!(c.detail.contains("same as this aule"), "{c}");

        // A different build: a warning whose fix names this binary by its
        // full path, since plain `aule` under sudo would be the old copy.
        let c = service(&bin, &newer, None);
        assert_eq!(c.status, Status::Warn, "{c}");
        let real = std::fs::canonicalize(&newer).unwrap();
        assert!(
            c.detail.contains(&format!(
                "sudo install -o root -m 755 {} {}",
                real.display(),
                bin.display()
            )),
            "{c}"
        );
        assert!(c.detail.contains(crate::service::RESTART_COMMAND), "{c}");
        assert!(!c.detail.contains("check it is the build"), "{c}");
        // If others could change this aule, the command comes with a caution.
        let c = service_check(&ServiceEnv {
            bin: Ok(Some(bin.clone())),
            exe: newer.clone(),
            not_root_only: None,
            exe_not_root_only: Some("/home/ray belongs to ray".into()),
            root_copy: None,
            copy_blocked: None,
        });
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(
            c.detail
                .contains("(/home/ray belongs to ray, so check it is the build you mean first)"),
            "{c}"
        );
        // The service runs init's root-owned copy and this aule isn't
        // root's alone (Homebrew after an upgrade): init --repair fixes it.
        let c = service_check(&ServiceEnv {
            bin: Ok(Some(bin.clone())),
            exe: newer.clone(),
            not_root_only: None,
            exe_not_root_only: Some("/home/ray belongs to ray".into()),
            root_copy: Some(bin.clone()),
            copy_blocked: None,
        });
        let real = std::fs::canonicalize(&newer).unwrap();
        assert!(
            c.detail
                .ends_with(&format!(": sudo {} init --repair", real.display())),
            "{c}"
        );
        assert!(!c.detail.contains("sudo install"), "{c}");
        // A root-only aule isn't copied by init: the copy command stays.
        let c = service_check(&ServiceEnv {
            bin: Ok(Some(bin.clone())),
            exe: newer.clone(),
            not_root_only: None,
            exe_not_root_only: None,
            root_copy: Some(bin.clone()),
            copy_blocked: None,
        });
        assert!(c.detail.contains("sudo install -o root -m 755 "), "{c}");
        // A path with a space is quoted in the command.
        let spaced = dir.path().join("my builds");
        std::fs::create_dir(&spaced).unwrap();
        std::fs::write(spaced.join("aule"), "aule 3").unwrap();
        let c = service(&bin, &spaced.join("aule"), None);
        let real = std::fs::canonicalize(spaced.join("aule")).unwrap();
        assert!(
            c.detail
                .contains(&format!("-m 755 '{}' {}", real.display(), bin.display())),
            "{c}"
        );
        assert_eq!(sh_quote(Path::new("/a/it's")), "'/a/it'\\''s'");

        // Someone else can change it: a failure whatever its contents.
        // The fix is init --repair, by this aule's full path, and no
        // command that would copy the suspect file.
        for exe in [&bin, &newer] {
            let c = service(&bin, exe, Some("/x belongs to ray"));
            assert_eq!(c.status, Status::Fail, "{c}");
            assert!(c.detail.contains("/x belongs to ray"), "{c}");
            assert!(c.detail.contains(ROOT_RISK), "{c}");
            assert!(!c.detail.contains("sudo install"), "{c}");
            assert!(
                c.detail
                    .contains(&format!("`sudo {} init --repair`", exe.display())),
                "{c}"
            );
        }
    }

    #[test]
    fn a_wrapper_in_the_service_definition_is_never_an_install_target() {
        let dir = tempfile::tempdir().unwrap();
        let (nice, exe) = (dir.path().join("nice"), dir.path().join("aule"));
        std::fs::write(&nice, "nice").unwrap();
        std::fs::write(&exe, "aule").unwrap();
        let c = service(&nice, &exe, None);
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains("not aule directly"), "{c}");
        assert!(c.detail.contains(UNVERIFIED), "{c}");
        assert!(!c.detail.contains("sudo install"), "{c}");
        // Whatever the service starts is still checked for who can change it.
        // Nor where init can't act: no safe place for the copy, or the
        // service already runs from where the copy goes.
        let aule = dir.path().join("aule");
        for (root_copy, copy_blocked) in [
            (None, Some("/usr/local/bin belongs to ray".to_owned())),
            (Some(aule.clone()), None),
        ] {
            let blocked = copy_blocked.is_some();
            let c = service_check(&ServiceEnv {
                bin: Ok(Some(aule.clone())),
                exe: aule.clone(),
                not_root_only: Some("/x belongs to ray".into()),
                exe_not_root_only: None,
                root_copy,
                copy_blocked,
            });
            assert_eq!(c.status, Status::Fail, "{c}");
            assert!(c.detail.contains("Install a build you trust"), "{c}");
            assert_eq!(
                c.detail
                    .contains("/usr/local/bin belongs to ray. Make that root's alone"),
                blocked,
                "{c}"
            );
        }
        // init doesn't move a wrapper, so --repair isn't the advice.
        let c = service(&nice, &exe, Some("/x belongs to ray"));
        assert_eq!(c.status, Status::Fail, "{c}");
        assert!(c.detail.contains(ROOT_RISK), "{c}");
        assert!(!c.detail.contains("sudo install"), "{c}");
        assert!(!c.detail.contains("init --repair"), "{c}");
    }

    #[test]
    fn a_service_binary_that_isn_t_a_file_fails() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("aule");
        std::fs::write(&exe, "aule").unwrap();
        // A file can't be looked inside: not "missing", so not a failure.
        let c = service(&exe.join("aule"), &exe, None);
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains("can't check"), "{c}");
        for bin in [dir.path().join("gone/aule"), dir.path().to_path_buf()] {
            let c = service(&bin, &exe, None);
            assert_eq!(c.status, Status::Fail, "{c}");
            assert!(c.detail.contains("isn't a file"), "{c}");
            assert!(c.detail.contains("run `sudo aule init` again"), "{c}");
        }
        // A bare name is a unit systemd can start: not a failure.
        let c = service(Path::new("aule"), &exe, None);
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains("by name"), "{c}");
        assert!(c.detail.contains(UNVERIFIED), "{c}");
    }

    #[test]
    fn no_service_or_an_unreadable_one_is_a_warning() {
        let env = |bin| ServiceEnv {
            bin,
            exe: PathBuf::from("/nonexistent/aule"),
            not_root_only: None,
            exe_not_root_only: None,
            root_copy: None,
            copy_blocked: None,
        };
        let c = service_check(&env(Ok(None)));
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains("isn't installed"), "{c}");
        let c = service_check(&env(Err("systemctl: not found".into())));
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains("systemctl: not found"), "{c}");
    }

    fn user(name: &str, uid: u32, gid: u32) -> JobUser {
        JobUser {
            name: name.into(),
            uid,
            gid,
            home: "/home/x".into(),
        }
    }

    #[test]
    fn root_and_privileged_groups_fail() {
        let groups = |g: &str| match g {
            "sudo" => Some((27, vec!["admin-person".to_owned()])),
            "docker" => Some((984, vec![])),
            _ => None,
        };
        assert_eq!(
            user_privileges("u", &user("root", 0, 0), groups).status,
            Status::Fail
        );
        let c = user_privileges("u", &user("admin-person", 1000, 1000), groups);
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains("sudo"), "{c}");
        // Primary group counts too.
        assert_eq!(
            user_privileges("u", &user("dockery", 1001, 984), groups).status,
            Status::Fail
        );
        assert_eq!(
            user_privileges("u", &user("aule-ci", 1002, 1002), groups).status,
            Status::Pass
        );
    }

    /// Every tool installed, git at `git`; `system` is what `git config`
    /// reports, and it panics if asked when `system` is `None`.
    struct LfsEnv {
        system: Option<Result<Option<String>, String>>,
        lfs_installed: bool,
        git: PathBuf,
        /// The git it was asked to run.
        ran: std::cell::RefCell<Option<PathBuf>>,
    }

    impl Env for LfsEnv {
        fn users(&self) -> &dyn UserDb {
            &SystemUsers
        }
        fn find_tool(&self, tool: &str, _path: &str) -> Option<PathBuf> {
            (tool != "git-lfs" || self.lfs_installed).then(|| self.git.clone())
        }
        fn git_config(
            &self,
            git: &Path,
            _env: &BTreeMap<String, String>,
            key: &str,
        ) -> Result<Option<String>, String> {
            assert_eq!(key, LFS_KEY);
            *self.ran.borrow_mut() = Some(git.to_path_buf());
            self.system.clone().expect("git must not run here")
        }
    }

    fn lfs_in(
        home: Option<&Path>,
        system: Result<Option<&str>, &str>,
        lfs_installed: bool,
        required: bool,
    ) -> Option<Check> {
        let env = LfsEnv {
            system: Some(system.map(|f| f.map(str::to_owned)).map_err(str::to_owned)),
            lfs_installed,
            // A real file, so it can be resolved.
            git: PathBuf::from("/bin/sh"),
            ran: std::cell::RefCell::default(),
        };
        let mut slot_env = BTreeMap::new();
        if let Some(h) = home {
            slot_env.insert("HOME".to_owned(), h.display().to_string());
        }
        lfs_filter_check("p", "aule-p", &slot_env, None, &[], required, &env)
    }

    #[test]
    fn doctor_prints_no_raw_control_characters() {
        let c = check(
            Status::Pass,
            "p",
            "git-lfs filter-process\u{1b}[1A\u{1b}[2K\r\u{7}",
        );
        let shown = c.to_string();
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
        assert!(shown.contains("\\u{1b}[1A"), "{shown}");
        assert_eq!(printable("plain ✓ text"), "plain ✓ text");
    }

    #[test]
    fn links_in_the_job_user_s_config_paths_aren_t_followed() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("cfg"), LFS_SECTION).unwrap();
        std::os::unix::fs::symlink(elsewhere.path().join("cfg"), home.path().join(".gitconfig"))
            .unwrap();
        let c = lfs_in(Some(home.path()), Ok(None), true, true).unwrap();
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains(".gitconfig is a link"), "{c}");
        // A linked folder on the way, too.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(elsewhere.path().join("git")).unwrap();
        std::fs::write(elsewhere.path().join("git/config"), LFS_SECTION).unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), home.path().join(".config")).unwrap();
        let c = lfs_in(Some(home.path()), Ok(None), true, true).unwrap();
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains(".config is a link"), "{c}");
    }

    #[test]
    fn the_git_doctor_runs_gets_the_system_path_not_the_job_s() {
        let jobdir = tempfile::tempdir().unwrap();
        let mut slot = BTreeMap::new();
        slot.insert(
            "PATH".to_owned(),
            format!("{}:/usr/bin:/bin", jobdir.path().display()),
        );
        slot.insert(
            "RUNNER_TOOL_CACHE".to_owned(),
            jobdir.path().display().to_string(),
        );
        slot.insert("GIT_CONFIG_SYSTEM".to_owned(), "/etc/x".to_owned());
        slot.insert("GIT_CONFIG_KEY_0".to_owned(), "a.b".to_owned());
        let env = scope_env(&slot);
        assert_eq!(env["PATH"], crate::config::DEFAULT_PATH);
        assert_eq!(env["GIT_CONFIG_SYSTEM"], "/etc/x");
        assert_eq!(env["GIT_CONFIG_KEY_0"], "a.b");
        assert!(!env.contains_key("RUNNER_TOOL_CACHE"));
        // A script git that looks up `sh` by name finds the system's, not
        // one planted in the job's PATH folder.
        let planted = script(jobdir.path(), "sh", "echo planted > \"$0.ran\"\nexit 0\n");
        let gitdir = tempfile::tempdir().unwrap();
        let git = gitdir.path().join("git");
        std::fs::write(&git, "#!/usr/bin/env sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&git, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        assert_eq!(
            run_git(&git, &slot, std::time::Duration::from_secs(10)),
            Ok(None)
        );
        assert!(!planted.with_extension("ran").exists() && !jobdir.path().join("sh.ran").exists());
    }

    #[test]
    fn doctor_shows_only_the_start_of_a_long_value_and_escapes_hidden_characters() {
        let home = tempfile::tempdir().unwrap();
        let long = format!(
            "[filter \"lfs\"]\nprocess = git-lfs filter-process{}\n",
            " x".repeat(5000)
        );
        std::fs::write(home.path().join(".gitconfig"), long).unwrap();
        let c = lfs_in(Some(home.path()), Ok(None), true, true).unwrap();
        assert_eq!(c.status, Status::Pass);
        assert!(c.detail.len() < 400, "{}", c.detail.len());
        assert!(c.detail.contains('…'), "{c}");
        let shown = check(Status::Pass, "p", "a\u{202e}b\u{200b}c").to_string();
        assert!(
            shown.contains("\\u{202e}") && shown.contains("\\u{200b}"),
            "{shown}"
        );
    }

    #[test]
    fn a_pool_s_own_global_config_isn_t_guessed_at() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".gitconfig"), LFS_SECTION).unwrap();
        let env = LfsEnv {
            system: Some(Ok(None)),
            lfs_installed: true,
            git: PathBuf::from("/bin/sh"),
            ran: std::cell::RefCell::default(),
        };
        let mut slot = BTreeMap::new();
        slot.insert("HOME".to_owned(), home.path().display().to_string());
        slot.insert(
            "GIT_CONFIG_GLOBAL".to_owned(),
            "/etc/aule/jobs.gitconfig".to_owned(),
        );
        let c = lfs_filter_check("p", "aule-p", &slot, None, &[], true, &env).unwrap();
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains("GIT_CONFIG_GLOBAL"), "{c}");
    }

    #[test]
    fn only_the_job_user_s_own_config_files_are_read() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".gitconfig"), LFS_SECTION).unwrap();
        let me = nix::unistd::geteuid().as_raw();
        assert!(
            read_config_file(home.path(), ".gitconfig", Some(me))
                .unwrap()
                .is_some()
        );
        let err =
            read_config_file(home.path(), ".gitconfig", Some(me.wrapping_add(1))).unwrap_err();
        assert!(err.contains("not the job user"), "{err}");
        assert_eq!(read_config_file(home.path(), "missing", Some(me)), Ok(None));
        assert_eq!(
            read_config_file(home.path(), "no/such/config", Some(me)),
            Ok(None)
        );
    }

    #[test]
    fn a_linked_base_folder_isn_t_followed() {
        // XDG_CONFIG_HOME pointing at a folder the job made a link.
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir(elsewhere.path().join("git")).unwrap();
        std::fs::write(elsewhere.path().join("git/config"), LFS_SECTION).unwrap();
        let xdg = home.path().join("xdg");
        std::os::unix::fs::symlink(elsewhere.path(), &xdg).unwrap();
        let err = read_config_file(&xdg, "git/config", None).unwrap_err();
        assert!(err.contains("xdg is a link"), "{err}");
        // The real folder above the base may itself be reached by a link
        // (macOS's /var -> /private/var), which is fine.
        let real = tempfile::tempdir().unwrap();
        std::fs::create_dir(real.path().join("h")).unwrap();
        std::fs::write(real.path().join("h/.gitconfig"), LFS_SECTION).unwrap();
        let alias = home.path().join("alias");
        std::os::unix::fs::symlink(real.path(), &alias).unwrap();
        assert!(
            read_config_file(&alias.join("h"), ".gitconfig", None)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn a_root_doctor_won_t_run_a_git_any_job_user_could_replace() {
        use std::os::unix::fs::PermissionsExt;
        let open = tempfile::tempdir().unwrap();
        let script_path = script(open.path(), "git", "exit 0\n");
        // Reached through a link in a safe folder.
        let safe = tempfile::tempdir().unwrap();
        let git = safe.path().join("git");
        std::os::unix::fs::symlink(&script_path, &git).unwrap();
        std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let this = (4_000_000_321, 4_000_000_321);
        let lfs_env = |system: Option<Result<Option<String>, String>>| LfsEnv {
            system,
            lfs_installed: true,
            git: git.clone(),
            ran: std::cell::RefCell::default(),
        };
        let env = lfs_env(None);
        let c =
            lfs_filter_check("p", "aule-p", &BTreeMap::new(), Some(this), &[], true, &env).unwrap();
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains("anyone can write"), "{c}");
        // Once it's safe, git runs, from the resolved path, not the link.
        std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let env = lfs_env(Some(Ok(Some(
            "file:/etc/gitconfig git-lfs filter-process".into(),
        ))));
        let c =
            lfs_filter_check("p", "aule-p", &BTreeMap::new(), Some(this), &[], true, &env).unwrap();
        assert_eq!(c.status, Status::Pass, "{c}");
        assert_eq!(
            env.ran.borrow().as_deref(),
            Some(std::fs::canonicalize(&script_path).unwrap().as_path())
        );
        // Another pool's job user counts too: one whose group can write
        // to the folder git is in, though this pool's user can't.
        std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
        let group = std::os::unix::fs::MetadataExt::gid(&std::fs::metadata(open.path()).unwrap());
        let other_pool = (4_000_000_654, group);
        let env = lfs_env(None);
        let c = lfs_filter_check(
            "p",
            "aule-p",
            &BTreeMap::new(),
            Some(this),
            &[this, other_pool],
            true,
            &env,
        )
        .unwrap();
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains("group can write"), "{c}");
    }

    const LFS_SECTION: &str =
        "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tprocess = git-lfs filter-process\n";

    #[test]
    fn a_job_user_without_the_lfs_filter_fails_when_the_pool_needs_git_lfs() {
        let c = lfs_in(None, Ok(None), true, true).unwrap();
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains("git lfs install --system"), "{c}");
        assert_eq!(
            lfs_in(None, Ok(None), true, false).unwrap().status,
            Status::Warn
        );
        let c = lfs_in(
            None,
            Ok(Some("file:/etc/gitconfig git-lfs filter-process")),
            true,
            true,
        )
        .unwrap();
        assert_eq!(c.status, Status::Pass);
        assert!(c.detail.contains("/etc/gitconfig"), "{c}");
        let c = lfs_in(None, Err("boom"), true, true).unwrap();
        assert_eq!(c.status, Status::Warn);
        assert!(c.detail.contains("boom"), "{c}");
        assert!(
            lfs_in(None, Ok(None), false, false).is_none(),
            "no git-lfs, nothing to check"
        );
    }

    #[test]
    fn the_job_user_s_own_gitconfig_counts_and_is_read_as_a_file() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".gitconfig"), LFS_SECTION).unwrap();
        let c = lfs_in(Some(home.path()), Ok(None), true, true).unwrap();
        assert_eq!(c.status, Status::Pass, "{c}");
        assert!(
            c.detail.contains(".gitconfig git-lfs filter-process"),
            "{c}"
        );
        // The XDG location too.
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".config/git")).unwrap();
        std::fs::write(home.path().join(".config/git/config"), LFS_SECTION).unwrap();
        assert_eq!(
            lfs_in(Some(home.path()), Ok(None), true, true)
                .unwrap()
                .status,
            Status::Pass
        );
    }

    #[test]
    fn a_fifo_for_a_gitconfig_can_t_hold_doctor() {
        let home = tempfile::tempdir().unwrap();
        nix::unistd::mkfifo(
            &home.path().join(".gitconfig"),
            nix::sys::stat::Mode::from_bits_truncate(0o600),
        )
        .unwrap();
        let started = std::time::Instant::now();
        let c = lfs_in(Some(home.path()), Ok(None), true, true).unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(c.status, Status::Warn, "{c}");
        assert!(c.detail.contains("isn't a regular file"), "{c}");
    }

    #[test]
    fn finds_the_lfs_process_setting_as_git_lfs_install_writes_it() {
        assert_eq!(
            lfs_process_in(LFS_SECTION).as_deref(),
            Some("git-lfs filter-process")
        );
        assert_eq!(
            lfs_process_in("[Filter \"lfs\"]\nProcess = git-lfs filter-process ; note\n")
                .as_deref(),
            Some("git-lfs filter-process")
        );
        assert_eq!(lfs_process_in("[filter \"other\"]\nprocess = x\n"), None);
        assert_eq!(
            lfs_process_in("[filter \"lfs\"]\nsmudge = x\n[core]\nprocess = y\n"),
            None
        );
        assert_eq!(lfs_process_in("[filter \"lfs\"]\nprocess =\n"), None);
    }

    /// Writes an executable script. A fork elsewhere in the test process
    /// can briefly hold the file open for writing, which makes exec fail
    /// with ETXTBSY, so callers retry on that.
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    fn run_git(
        git: &Path,
        env: &BTreeMap<String, String>,
        timeout: std::time::Duration,
    ) -> Result<Option<String>, String> {
        for _ in 0..50 {
            match git_config_within(git, env, LFS_KEY, timeout) {
                Err(e) if e.contains("Text file busy") => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                r => return r,
            }
        }
        panic!("{} stayed busy", git.display())
    }

    #[test]
    fn git_reads_the_system_scope_but_not_the_job_user_s() {
        let Some(git) = find_in_path("git", "/usr/bin:/usr/local/bin:/opt/homebrew/bin:/bin")
        else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("system");
        std::fs::write(&system, "").unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(home.join(".gitconfig"), LFS_SECTION).unwrap();
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), home.display().to_string());
        env.insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
        env.insert("GIT_CONFIG_SYSTEM".to_owned(), system.display().to_string());
        let ten = std::time::Duration::from_secs(10);
        assert_eq!(
            run_git(&git, &env, ten),
            Ok(None),
            "~/.gitconfig must not count here"
        );
        std::fs::write(&system, LFS_SECTION).unwrap();
        let got = run_git(&git, &env, ten).unwrap().unwrap();
        assert!(got.ends_with(" git-lfs filter-process"), "{got}");
        assert!(got.contains("system"), "{got}");
    }

    #[test]
    fn a_git_that_exits_1_with_an_error_isn_t_a_missing_key() {
        let dir = tempfile::tempdir().unwrap();
        let ten = std::time::Duration::from_secs(10);
        let git = script(
            dir.path(),
            "git",
            "echo 'xcrun: error: invalid active developer path' >&2\nexit 1\n",
        );
        let err = run_git(&git, &BTreeMap::new(), ten).unwrap_err();
        assert!(err.contains("invalid active developer path"), "{err}");
        let git = script(dir.path(), "git2", "exit 1\n");
        assert_eq!(run_git(&git, &BTreeMap::new(), ten), Ok(None));
    }

    /// Whether `pid` is gone: no such process, or a zombie waiting to be
    /// reaped (a container's PID 1 may never reap it).
    fn gone(pid: i32) -> bool {
        if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_err() {
            return true;
        }
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| {
            s.rsplit(')')
                .next()
                .is_some_and(|r| r.trim_start().starts_with('Z'))
        })
    }

    #[test]
    fn a_git_that_hangs_is_killed_with_what_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("child.pid");
        let git = script(
            dir.path(),
            "git",
            &format!("sleep 60 &\necho $! > {}\nwait\n", pidfile.display()),
        );
        let started = std::time::Instant::now();
        let err = run_git(
            &git,
            &BTreeMap::new(),
            std::time::Duration::from_millis(500),
        )
        .unwrap_err();
        assert!(err.contains("took over"), "{err}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        let pid: i32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !gone(pid) {
            assert!(
                std::time::Instant::now() < deadline,
                "sleep {pid} is still running"
            );
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[test]
    fn a_git_that_leaves_something_holding_its_output_doesn_t_hold_doctor() {
        let dir = tempfile::tempdir().unwrap();
        let git = script(
            dir.path(),
            "git",
            "sleep 60 &\necho 'file:x git-lfs filter-process'\n",
        );
        let started = std::time::Instant::now();
        let got = run_git(&git, &BTreeMap::new(), std::time::Duration::from_secs(10)).unwrap();
        assert_eq!(got.as_deref(), Some("file:x git-lfs filter-process"));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn a_git_the_job_user_could_replace_isn_t_run() {
        use std::os::unix::fs::PermissionsExt;
        let me = nix::unistd::geteuid().as_raw();
        let my_gid = nix::unistd::getegid().as_raw();
        let dir = tempfile::tempdir().unwrap();
        let git = script(dir.path(), "git", "exit 0\n");
        // We own it: as the job user, we could replace it.
        let why = resolve_unreplaceable(&git, me, my_gid).unwrap_err();
        assert!(why.contains("owns"), "{why}");
        // Seen as another user with no group in common, it's fine, and the
        // resolved path comes back.
        let other = 4_000_000_000u32.wrapping_add(me % 1000);
        let other_gid = 4_000_000_000u32.wrapping_add(my_gid % 1000);
        let real = resolve_unreplaceable(&git, other, other_gid).unwrap();
        assert_eq!(real, std::fs::canonicalize(&git).unwrap());
        // A folder anyone can write to, and one the job user's group can.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let why = resolve_unreplaceable(&git, other, other_gid).unwrap_err();
        assert!(why.contains("anyone can write"), "{why}");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
        let group = std::os::unix::fs::MetadataExt::gid(&std::fs::metadata(dir.path()).unwrap());
        let why = resolve_unreplaceable(&git, other, group).unwrap_err();
        assert!(why.contains("group"), "{why}");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        // The system's own git is fine.
        if let Some(sys) = find_in_path("git", "/usr/bin") {
            assert!(resolve_unreplaceable(&sys, other, other_gid).is_ok());
        }
    }

    #[test]
    fn a_group_the_job_user_is_a_member_of_counts() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let git = script(dir.path(), "git", "exit 0\n");
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o775)).unwrap();
        let group = std::os::unix::fs::MetadataExt::gid(&std::fs::metadata(dir.path()).unwrap());
        let other = 4_000_000_456;
        let member = |g: u32| g == group;
        let why = resolve_unreplaceable_by(&git, other, &member).unwrap_err();
        assert!(why.contains("group can write"), "{why}");
        assert!(resolve_unreplaceable_by(&git, other, &|_| false).is_ok());
    }

    #[test]
    fn a_link_to_a_replaceable_git_or_to_nothing_isn_t_run() {
        use std::os::unix::fs::PermissionsExt;
        let other = 4_000_000_123u32;
        let other_gid = 4_000_000_123u32;
        let safe = tempfile::tempdir().unwrap();
        let open = tempfile::tempdir().unwrap();
        let target = script(open.path(), "git", "exit 0\n");
        std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        let link = safe.path().join("git");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let why = resolve_unreplaceable(&link, other, other_gid).unwrap_err();
        assert!(why.contains("anyone can write"), "{why}");
        // A link through a second link in a writable folder.
        let hop = open.path().join("hop");
        std::os::unix::fs::symlink("/bin/sh", &hop).unwrap();
        let link2 = safe.path().join("git2");
        std::os::unix::fs::symlink(&hop, &link2).unwrap();
        let why = resolve_unreplaceable(&link2, other, other_gid).unwrap_err();
        assert!(why.contains("anyone can write"), "{why}");
        // A folder on the way that is a link into a writable folder.
        std::fs::create_dir(open.path().join("real")).unwrap();
        script(&open.path().join("real"), "git", "exit 0\n");
        std::os::unix::fs::symlink(open.path().join("real"), safe.path().join("bin")).unwrap();
        let why =
            resolve_unreplaceable(&safe.path().join("bin/git"), other, other_gid).unwrap_err();
        assert!(why.contains("anyone can write"), "{why}");
        // A dangling link fails closed.
        std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_file(&target).unwrap();
        let why = resolve_unreplaceable(&link, other, other_gid).unwrap_err();
        assert!(why.contains("can't"), "{why}");
    }

    #[test]
    fn finds_tools_on_a_path() {
        assert!(find_in_path("sh", "/nonexistent:/bin:/usr/bin").is_some());
        assert!(find_in_path("definitely-not-a-tool-xyz", "/bin:/usr/bin").is_none());
    }
    #[test]
    fn missing_developer_tools_fail_for_a_pool_that_uses_apple_s_git() {
        let dir = tempfile::tempdir().unwrap();
        let with_git = |name: &str| {
            let dev = dir.path().join(name);
            std::fs::create_dir_all(dev.join("usr/bin")).unwrap();
            std::fs::write(dev.join("usr/bin/git"), "git").unwrap();
            dev
        };
        let dev = with_git("Developer");
        let no_clt = dir.path().join("no-clt");
        let uses = [("mac", None)];
        // Not macOS: no shims, no check.
        assert_eq!(developer_tools_checks(None, &uses, &no_clt).len(), 0);

        // A folder with a git in it.
        let c = developer_tools_checks(Some(Ok(dev.clone())), &uses, &no_clt);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].status, Status::Pass, "{}", c[0]);

        // None, or one that is gone (an Xcode moved to the bin): a failure
        // if a pool's jobs would run the stub, a warning if none would.
        let gone = dir.path().join("Xcode-old/Contents/Developer");
        for system in [
            Err("no Xcode or Command Line Tools are installed".to_owned()),
            Ok(gone),
        ] {
            let c = &developer_tools_checks(Some(system.clone()), &uses, &no_clt)[0];
            assert_eq!(c.status, Status::Fail, "{c}");
            assert!(
                c.detail.contains("/usr/bin/git, which a pool's jobs use"),
                "{c}"
            );
            assert!(c.detail.contains("xcode-select --install"), "{c}");
            let c = &developer_tools_checks(Some(system.clone()), &[], &no_clt)[0];
            assert_eq!(c.status, Status::Warn, "{c}");
            // With the Command Line Tools there, selecting them is the fix.
            let clt = with_git("CommandLineTools");
            let c = &developer_tools_checks(Some(system), &uses, &clt)[0];
            assert!(
                c.detail
                    .ends_with(&format!("`sudo xcode-select -s {}`", clt.display())),
                "{c}"
            );
            assert!(!c.detail.contains("--install"), "{c}");
            std::fs::remove_dir_all(clt).unwrap();
        }
    }

    #[test]
    fn a_pool_s_own_developer_dir_is_the_one_checked_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("Xcode.app");
        let dev = app.join("Contents/Developer");
        std::fs::create_dir_all(dev.join("usr/bin")).unwrap();
        std::fs::write(dev.join("usr/bin/git"), "git").unwrap();
        let clt = dir.path().join("clt");
        let nothing = || {
            Some(Err(
                "no Xcode or Command Line Tools are installed".to_owned()
            ))
        };

        // The pool names a working Xcode (the app, or its Developer folder):
        // it passes, and the system having none is only a warning.
        for own in [&app, &dev] {
            let c = developer_tools_checks(nothing(), &[("mac", own.to_str())], &clt);
            assert_eq!(c.len(), 2);
            assert_eq!(c[0].status, Status::Warn, "{}", c[0]);
            assert_eq!(c[1].status, Status::Pass, "{}", c[1]);
            assert!(c[1].what.starts_with("mac: "), "{}", c[1]);
        }
        // It names one that isn't there: its failure, whatever the system has.
        let c = developer_tools_checks(Some(Ok(dev.clone())), &[("mac", Some("/gone"))], &clt);
        assert_eq!(c[0].status, Status::Pass, "{}", c[0]);
        assert_eq!(c[1].status, Status::Fail, "{}", c[1]);
        assert!(c[1].detail.contains("DEVELOPER_DIR=/gone"), "{}", c[1]);
    }

    #[test]
    fn with_nothing_selected_the_default_places_are_used_as_macos_does() {
        let missing = || Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        let xcode = Path::new("/Applications/Xcode.app/Contents/Developer");
        let clt = Path::new(COMMAND_LINE_TOOLS);
        // The selection wins.
        assert_eq!(
            selected_developer_dir(Ok(PathBuf::from("/x")), |_| true),
            Ok(PathBuf::from("/x"))
        );
        // No selection: Xcode in /Applications, then the Command Line Tools.
        assert_eq!(
            selected_developer_dir(missing(), |_| true),
            Ok(xcode.to_path_buf())
        );
        assert_eq!(
            selected_developer_dir(missing(), |p| p == clt),
            Ok(clt.to_path_buf())
        );
        assert!(selected_developer_dir(missing(), |_| false).is_err());
        // A link that can't be read isn't "nothing selected".
        let denied = Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        let err = selected_developer_dir(denied, |_| true).unwrap_err();
        assert!(err.contains("can't read"), "{err}");
    }
}
