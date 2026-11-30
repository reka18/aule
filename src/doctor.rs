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
        write!(f, "{mark} {}: {}", self.what, self.detail)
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
    /// `git config --show-origin --get key` as a job's git sees it: with
    /// only the slot's environment, from `/`, and as the job user when aulë
    /// is root. `Ok(None)` when the key isn't set.
    fn git_config(
        &self,
        git: &Path,
        env: &BTreeMap<String, String>,
        run_as: Option<(u32, u32)>,
        key: &str,
    ) -> Result<Option<String>, String> {
        git_config(git, env, run_as, key)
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
        out.extend(lfs_check(name, plan, env));
    }
    out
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
fn lfs_check(pool: &str, plan: &PoolPlan, env: &dyn Env) -> Option<Check> {
    let slot = plan.spec.slots.first()?;
    let required = plan.require_tools.iter().any(|t| t == "git-lfs");
    lfs_filter_check(pool, &plan.user.name, &slot.env, slot.run_as, required, env)
}

fn lfs_filter_check(
    pool: &str,
    user: &str,
    slot_env: &BTreeMap<String, String>,
    run_as: Option<(u32, u32)>,
    required: bool,
    env: &dyn Env,
) -> Option<Check> {
    let path = slot_env.get("PATH").map_or("", String::as_str);
    env.find_tool("git-lfs", path)?;
    let git = env.find_tool("git", path)?;
    let what = format!("{pool}: git lfs filter");
    Some(
        match env.git_config(&git, slot_env, run_as, "filter.lfs.process") {
            Ok(Some(v)) => check(Status::Pass, what, format!("{user}'s git has it ({v})")),
            Ok(None) => check(
                if required { Status::Fail } else { Status::Warn },
                what,
                format!(
                    "{user}'s git has no LFS filter, so `git lfs pull` leaves pointer files \
                     in place of LFS files; set it for every user with: \
                     sudo git lfs install --system"
                ),
            ),
            Err(e) => check(
                Status::Warn,
                what,
                format!("can't read {user}'s git config: {e}"),
            ),
        },
    )
}

fn git_config(
    git: &Path,
    env: &BTreeMap<String, String>,
    run_as: Option<(u32, u32)>,
    key: &str,
) -> Result<Option<String>, String> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(git);
    cmd.args(["config", "--show-origin", "--get", key])
        .env_clear()
        .envs(env)
        .current_dir("/")
        .stdin(std::process::Stdio::null());
    if let Some((uid, gid)) = run_as {
        let me = nix::unistd::geteuid();
        if me.is_root() {
            cmd.uid(uid).gid(gid);
        } else if me.as_raw() != uid {
            return Err(format!(
                "only root can run git as uid {uid}; run sudo aule doctor"
            ));
        }
    }
    let out = cmd
        .output()
        .map_err(|e| format!("{}: {e}", git.display()))?;
    match out.status.code() {
        Some(0) => Ok(Some(
            String::from_utf8_lossy(&out.stdout)
                .trim()
                .replace('\t', " "),
        )),
        Some(1) => Ok(None),
        _ => Err(format!(
            "{} config: {}",
            git.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

fn find_in_path(tool: &str, path: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    path.split(':').map(|d| Path::new(d).join(tool)).find(|p| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    })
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

    /// Every tool installed; `filter` is what the job's git config holds.
    struct LfsEnv {
        filter: Result<Option<String>, String>,
        lfs_installed: bool,
    }

    impl Env for LfsEnv {
        fn users(&self) -> &dyn UserDb {
            &SystemUsers
        }
        fn find_tool(&self, tool: &str, _path: &str) -> Option<PathBuf> {
            (tool != "git-lfs" || self.lfs_installed).then(|| Path::new("/x/bin").join(tool))
        }
        fn git_config(
            &self,
            _git: &Path,
            _env: &BTreeMap<String, String>,
            _run_as: Option<(u32, u32)>,
            key: &str,
        ) -> Result<Option<String>, String> {
            assert_eq!(key, "filter.lfs.process");
            self.filter.clone()
        }
    }

    fn lfs(
        filter: Result<Option<&str>, &str>,
        lfs_installed: bool,
        required: bool,
    ) -> Option<Check> {
        let env = LfsEnv {
            filter: filter.map(|f| f.map(str::to_owned)).map_err(str::to_owned),
            lfs_installed,
        };
        lfs_filter_check("p", "aule-p", &BTreeMap::new(), None, required, &env)
    }

    #[test]
    fn a_job_user_without_the_lfs_filter_fails_when_the_pool_needs_git_lfs() {
        let c = lfs(Ok(None), true, true).unwrap();
        assert_eq!(c.status, Status::Fail);
        assert!(c.detail.contains("git lfs install --system"), "{c}");
        assert_eq!(lfs(Ok(None), true, false).unwrap().status, Status::Warn);
        let c = lfs(
            Ok(Some("file:/etc/gitconfig git-lfs filter-process")),
            true,
            true,
        )
        .unwrap();
        assert_eq!(c.status, Status::Pass);
        assert!(c.detail.contains("/etc/gitconfig"), "{c}");
        assert_eq!(lfs(Err("boom"), true, true).unwrap().status, Status::Warn);
        assert!(
            lfs(Ok(None), false, false).is_none(),
            "no git-lfs, nothing to check"
        );
    }

    #[test]
    fn reads_the_filter_from_the_job_s_own_git_config() {
        let Some(git) = find_in_path("git", "/usr/bin:/usr/local/bin:/opt/homebrew/bin:/bin")
        else {
            return;
        };
        let home = tempfile::tempdir().unwrap();
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), home.path().display().to_string());
        env.insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
        // The machine's own /etc/gitconfig may set the filter: leave it out.
        env.insert("GIT_CONFIG_NOSYSTEM".to_owned(), "1".to_owned());
        let key = "filter.lfs.process";
        assert_eq!(git_config(&git, &env, None, key), Ok(None));
        std::fs::write(
            home.path().join(".gitconfig"),
            "[filter \"lfs\"]\n\tprocess = git-lfs filter-process\n",
        )
        .unwrap();
        let got = git_config(&git, &env, None, key).unwrap().unwrap();
        assert!(got.ends_with(" git-lfs filter-process"), "{got}");
        assert!(got.contains(".gitconfig"), "{got}");
    }

    #[test]
    fn finds_tools_on_a_path() {
        assert!(find_in_path("sh", "/nonexistent:/bin:/usr/bin").is_some());
        assert!(find_in_path("definitely-not-a-tool-xyz", "/bin:/usr/bin").is_none());
    }
}
