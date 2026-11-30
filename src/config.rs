//! `aule.toml` (SPEC §10): parsing, validation, and turning it into the
//! pool and slot specs the supervisor runs.
//!
//! Loading is strict. Unknown keys are errors, so a typo can't silently
//! fall back to a default, and every problem is reported at once rather
//! than one per run.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::github::Scope;
use crate::slot::SlotSpec;
use crate::supervisor::{PoolSpec, Timing, VersionPolicy};

/// The PATH a job gets after the pool's `path_prepend`.
#[cfg(not(target_os = "macos"))]
pub const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// The PATH a job gets after the pool's `path_prepend`. On macOS it starts
/// with Homebrew's Apple Silicon prefix, as on GitHub's hosted macOS runners
/// and after `brew shellenv`. Homebrew on Intel Macs uses `/usr/local`,
/// which is already there.
#[cfg(target_os = "macos")]
pub const DEFAULT_PATH: &str = "/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "auto")]
    pub host_id: String,
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default = "latest")]
    pub runner_version: String,
    #[serde(default = "six_hours", deserialize_with = "duration")]
    pub shutdown_grace: Duration,
    /// The control socket `aule status` and `aule drain` talk to.
    #[serde(default = "default_socket")]
    pub socket: PathBuf,
    /// GitHub's API root; set it for GitHub Enterprise Server.
    #[serde(default = "default_api_url")]
    pub api_url: String,
    /// Where `actions/runner` tarballs come from (a mirror, or GHES).
    #[serde(default = "default_download_url")]
    pub download_url: String,
    #[serde(default)]
    pub alerts: Alerts,
    #[serde(default)]
    pub pools: BTreeMap<String, PoolConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Alerts {
    pub command: Option<String>,
    pub webhook: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolConfig {
    pub scope: ScopeConfig,
    pub auth: AuthConfig,
    pub slots: u32,
    #[serde(default)]
    pub labels: Vec<String>,
    /// Whether runners also get `self-hosted`, the OS and the arch. With
    /// them (the default) the pool takes any job asking only for those,
    /// such as `runs-on: [self-hosted, macOS]`; without, only jobs naming
    /// its own labels (`runs-on: my-label`), so it needs at least one.
    #[serde(default = "yes")]
    pub generic_labels: bool,
    #[serde(default = "default_group")]
    pub runner_group: String,
    pub name_prefix: Option<String>,
    /// The Unix user jobs run as. Unset: aulë's own user (for trying it out
    /// unprivileged; a real install always sets this).
    pub user: Option<String>,
    /// Run jobs with this primary group instead of the user's own, e.g.
    /// `"docker"` for pools whose jobs drive Docker. Root-equivalent for
    /// `docker`; `aule doctor` says so.
    pub group: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub path_prepend: Vec<String>,
    #[serde(default)]
    pub require_tools: Vec<String>,
    #[serde(default)]
    pub caches: Vec<CacheConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeConfig {
    pub org: Option<String>,
    pub repo: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AuthConfig {
    pub token_file: Option<PathBuf>,
    pub app_id: Option<u64>,
    pub installation_id: Option<u64>,
    pub key_file: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    pub name: String,
    pub env: String,
    #[serde(default = "yes")]
    pub per_slot: bool,
    /// Enforced from v0.2; accepted now so configs don't change later.
    pub max_size: Option<String>,
    pub keep_newest_per_tool: Option<u32>,
}

fn auto() -> String {
    "auto".into()
}
fn default_state_dir() -> PathBuf {
    "/var/lib/aule".into()
}
/// Where the control socket goes when the config doesn't say.
#[must_use]
pub fn default_socket() -> PathBuf {
    // macOS has no /run (and its root volume is read-only).
    if cfg!(target_os = "macos") {
        "/var/run/aule/aule.sock".into()
    } else {
        "/run/aule/aule.sock".into()
    }
}
fn default_api_url() -> String {
    "https://api.github.com".into()
}
fn default_download_url() -> String {
    crate::github::DOWNLOAD_BASE.into()
}
fn latest() -> String {
    "latest".into()
}
fn six_hours() -> Duration {
    Duration::from_hours(6)
}
fn default_group() -> String {
    "Default".into()
}
fn yes() -> bool {
    true
}

/// `"90s"`, `"30m"`, `"6h"`, `"1d"`, or a bare number of seconds.
fn duration<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Raw {
        Secs(u64),
        Text(String),
    }
    match Raw::deserialize(d)? {
        Raw::Secs(s) => Ok(Duration::from_secs(s)),
        Raw::Text(t) => parse_duration(&t).map_err(serde::de::Error::custom),
    }
}

pub fn parse_duration(t: &str) -> Result<Duration, String> {
    let t = t.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: u64 = num
        .parse()
        .map_err(|_| format!("bad duration {t:?}: expected e.g. \"90s\", \"30m\", \"6h\""))?;
    let mult = match unit.trim() {
        "" | "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        u => {
            return Err(format!(
                "bad duration unit {u:?} in {t:?}: use s, m, h or d"
            ));
        }
    };
    Ok(Duration::from_secs(n * mult))
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("can't read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{path}: {message}")]
    Parse { path: PathBuf, message: String },
    #[error("{path} has problems:\n{problems}")]
    Invalid { path: PathBuf, problems: String },
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path).map_err(|source| Error::Read {
            path: path.to_owned(),
            source,
        })?;
        let cfg: Config = toml::from_str(&text).map_err(|e| Error::Parse {
            path: path.to_owned(),
            message: e.to_string(),
        })?;
        let problems = cfg.problems();
        if problems.is_empty() {
            Ok(cfg)
        } else {
            let mut out = String::new();
            for p in &problems {
                let _ = writeln!(out, "  - {p}");
            }
            Err(Error::Invalid {
                path: path.to_owned(),
                problems: out.trim_end().to_owned(),
            })
        }
    }

    /// Everything wrong with an already-parsed config.
    #[must_use]
    pub fn problems(&self) -> Vec<String> {
        let mut p = Vec::new();
        if self.host_id != "auto" && !is_host_id(&self.host_id) {
            p.push(format!(
                "host_id {:?} must be \"auto\" or 6 lowercase hex characters",
                self.host_id
            ));
        }
        if self.runner_version != "latest"
            && !self
                .runner_version
                .split('.')
                .all(|x| x.parse::<u64>().is_ok())
        {
            p.push(format!(
                "runner_version {:?} must be \"latest\" or a version like \"2.338.2\"",
                self.runner_version
            ));
        }
        for (key, url) in [
            ("api_url", &self.api_url),
            ("download_url", &self.download_url),
        ] {
            if !url.starts_with("https://") && !url.starts_with("http://") {
                p.push(format!("{key} {url:?} must be an http(s) URL"));
            }
        }
        if !self.socket.is_absolute() {
            p.push(format!(
                "socket {} must be an absolute path",
                self.socket.display()
            ));
        }
        if !self.state_dir.is_absolute() {
            p.push(format!(
                "state_dir {} must be an absolute path",
                self.state_dir.display()
            ));
        }
        if self.pools.is_empty() {
            p.push("no [pools.<name>] defined".into());
        }
        let mut prefixes = BTreeMap::new();
        for (name, pool) in &self.pools {
            pool_problems(name, pool, &mut prefixes, &mut p);
        }
        p
    }

    #[must_use]
    pub fn version_policy(&self) -> VersionPolicy {
        if self.runner_version == "latest" {
            VersionPolicy::Latest
        } else {
            VersionPolicy::Pinned(self.runner_version.clone())
        }
    }
}

/// Problems with one pool. `prefixes` maps runner-name prefixes to the pool
/// that uses each, to catch two pools that would register the same names.
fn pool_problems(
    name: &str,
    pool: &PoolConfig,
    prefixes: &mut BTreeMap<String, String>,
    p: &mut Vec<String>,
) {
    let at = |m: String| format!("pools.{name}: {m}");
    if !is_name(name) {
        p.push(at(
            "pool names are lowercase letters, digits and '-', starting with a letter or digit"
                .into(),
        ));
    }
    match (&pool.scope.org, &pool.scope.repo) {
        (Some(_), None) => {}
        (None, Some(r))
            if r.split('/').count() == 2 && !r.starts_with('/') && !r.ends_with('/') => {}
        (None, Some(r)) => p.push(at(format!("scope.repo {r:?} must be \"owner/name\""))),
        _ => p.push(at("scope needs exactly one of org or repo".into())),
    }
    match (
        &pool.auth.token_file,
        pool.auth.app_id.or(pool.auth.installation_id).is_some() || pool.auth.key_file.is_some(),
    ) {
        (Some(_), false) => {}
        (None, true) => p.push(at(
            "GitHub App auth arrives in v0.2; use auth.token_file for now".into(),
        )),
        (Some(_), true) => p.push(at(
            "auth takes token_file or the app fields, not both".into()
        )),
        (None, false) => p.push(at("auth.token_file is required".into())),
    }
    if !(1..=64).contains(&pool.slots) {
        p.push(at(format!(
            "slots = {} must be between 1 and 64",
            pool.slots
        )));
    }
    if !pool.generic_labels && pool.labels.is_empty() {
        p.push(at(
            "generic_labels = false needs at least one label of its own".into(),
        ));
    }
    for l in &pool.labels {
        if l.is_empty() || l.contains(',') || l.chars().any(char::is_whitespace) {
            p.push(at(format!(
                "label {l:?} can't be empty or contain commas or spaces"
            )));
        }
    }
    let prefix = pool
        .name_prefix
        .clone()
        .unwrap_or_else(|| format!("aule-{name}"));
    if !is_name(&prefix) {
        p.push(at(format!(
            "name_prefix {prefix:?} must be lowercase letters, digits and '-'"
        )));
    }
    if let Some(other) = prefixes.insert(prefix.clone(), name.to_owned()) {
        p.push(at(format!(
            "name_prefix {prefix:?} is also used by pools.{other}; runner names would collide"
        )));
    }
    if let Some(g) = &pool.group
        && (g.is_empty() || g.contains(char::is_whitespace) || g.contains(':'))
    {
        p.push(at(format!("group {g:?} isn't a valid group name")));
    }
    for k in pool.env.keys() {
        if matches!(k.as_str(), "PATH" | "HOME" | "USER" | "LOGNAME") {
            p.push(at(format!(
                "env.{k} is set by aulë (use path_prepend for PATH)"
            )));
        } else if k.starts_with("ACTIONS_RUNNER_INPUT_") {
            p.push(at(format!(
                "env.{k} is reserved for the runner's own settings"
            )));
        }
    }
    let mut cache_names = std::collections::BTreeSet::new();
    for c in &pool.caches {
        if !is_name(&c.name) {
            p.push(at(format!(
                "cache name {:?} must be lowercase letters, digits and '-'",
                c.name
            )));
        }
        if !cache_names.insert(c.name.clone()) {
            p.push(at(format!("cache {:?} is declared twice", c.name)));
        }
        if pool.env.contains_key(&c.env) {
            p.push(at(format!(
                "cache {:?} sets {} which env also sets",
                c.name, c.env
            )));
        }
    }
}

fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !s.starts_with('-')
}

fn is_host_id(s: &str) -> bool {
    s.len() == 6
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Reads `{state_dir}/host-id`, creating it with 6 random hex characters on
/// first start. The id is part of every runner name, so it must be stable.
pub fn load_or_create_host_id(state_dir: &Path) -> std::io::Result<String> {
    let file = state_dir.join("host-id");
    match std::fs::read_to_string(&file) {
        Ok(s) if is_host_id(s.trim()) => return Ok(s.trim().to_owned()),
        Ok(s) => {
            return Err(std::io::Error::other(format!(
                "{} holds {:?}, not a 6-hex host id",
                file.display(),
                s.trim()
            )));
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        Err(_) => {}
    }
    let mut bytes = [0u8; 3];
    std::io::Read::read_exact(&mut std::fs::File::open("/dev/urandom")?, &mut bytes)?;
    let id = bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    });
    std::fs::create_dir_all(state_dir)?;
    std::fs::write(&file, format!("{id}\n"))?;
    Ok(id)
}

/// A job user, as the slot needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

/// Looks up users by name, so tests don't need real accounts.
pub trait UserDb {
    fn lookup(&self, name: &str) -> Option<JobUser>;
    /// The user aulë itself runs as, for pools without `user`.
    fn current(&self) -> Option<JobUser>;
    /// A group's gid and named members.
    fn group(&self, name: &str) -> Option<(u32, Vec<String>)>;
    /// A group's gid, for a pool's `group`.
    fn group_gid(&self, name: &str) -> Option<u32> {
        self.group(name).map(|(gid, _)| gid)
    }
}

/// The system's user database.
pub struct SystemUsers;

impl UserDb for SystemUsers {
    fn lookup(&self, name: &str) -> Option<JobUser> {
        let u = nix::unistd::User::from_name(name).ok().flatten()?;
        Some(JobUser {
            name: u.name,
            uid: u.uid.as_raw(),
            gid: u.gid.as_raw(),
            home: u.dir,
        })
    }
    fn group(&self, name: &str) -> Option<(u32, Vec<String>)> {
        nix::unistd::Group::from_name(name)
            .ok()
            .flatten()
            .map(|g| (g.gid.as_raw(), g.mem))
    }
    fn current(&self) -> Option<JobUser> {
        let u = nix::unistd::User::from_uid(nix::unistd::Uid::current())
            .ok()
            .flatten()?;
        Some(JobUser {
            name: u.name,
            uid: u.uid.as_raw(),
            gid: u.gid.as_raw(),
            home: u.dir,
        })
    }
}

/// A pool ready to run, except for `runner_group_id`, which is looked up
/// on GitHub by `runner_group` at start (repo scopes always use 1).
#[derive(Debug, Clone)]
pub struct PoolPlan {
    pub spec: PoolSpec,
    pub runner_group: String,
    pub token_file: PathBuf,
    pub user: JobUser,
    /// Every directory the pool needs, created and chowned at start.
    pub dirs: Vec<PathBuf>,
    pub require_tools: Vec<String>,
}

/// The labels a runner gets before the configured ones, unless its pool
/// sets `generic_labels = false`.
#[must_use]
pub fn default_labels(os: &str, arch: &str) -> Vec<String> {
    let os = match os {
        "linux" => "Linux",
        "macos" => "macOS",
        other => other,
    };
    let arch = match arch {
        "x86_64" => "X64",
        "aarch64" => "ARM64",
        other => other,
    };
    vec!["self-hosted".into(), os.into(), arch.into()]
}

impl Config {
    /// Turns a validated config into pool plans for this host.
    pub fn plan(&self, host_id: &str, users: &dyn UserDb) -> Result<Vec<PoolPlan>, Vec<String>> {
        let mut problems = Vec::new();
        let mut plans = Vec::new();
        for (name, pool) in &self.pools {
            let user = match &pool.user {
                Some(u) => users
                    .lookup(u)
                    .ok_or_else(|| format!("pools.{name}: user {u:?} doesn't exist")),
                None => users
                    .current()
                    .ok_or_else(|| format!("pools.{name}: can't look up aulë's own user")),
            };
            let mut user = match user {
                Ok(u) => u,
                Err(e) => {
                    problems.push(e);
                    continue;
                }
            };
            if let Some(g) = &pool.group {
                if let Some(gid) = users.group_gid(g) {
                    user.gid = gid;
                } else {
                    problems.push(format!("pools.{name}: group {g:?} doesn't exist"));
                    continue;
                }
            }
            let scope = match (&pool.scope.org, &pool.scope.repo) {
                (Some(o), _) => Scope::Org(o.clone()),
                (None, Some(r)) => {
                    let (owner, repo) = r.split_once('/').unwrap_or((r, ""));
                    Scope::Repo {
                        owner: owner.into(),
                        repo: repo.into(),
                    }
                }
                (None, None) => unreachable!("validated"),
            };
            let mut labels = if pool.generic_labels {
                default_labels(std::env::consts::OS, std::env::consts::ARCH)
            } else {
                Vec::new()
            };
            for l in &pool.labels {
                if !labels.iter().any(|x| x.eq_ignore_ascii_case(l)) {
                    labels.push(l.clone());
                }
            }
            let prefix = pool
                .name_prefix
                .clone()
                .unwrap_or_else(|| format!("aule-{name}"));
            let pool_dir = self.state_dir.join("pools").join(name);
            let mut dirs = Vec::new();
            let slots = (1..=pool.slots)
                .map(|n| {
                    let dir = pool_dir.join("slots").join(n.to_string());
                    let env = slot_env(pool, &user, &pool_dir, n, &mut dirs);
                    dirs.push(dir.clone());
                    SlotSpec {
                        pool: name.clone(),
                        index: n,
                        scope: scope.clone(),
                        labels: labels.clone(),
                        runner_group_id: 1,
                        name_prefix: prefix.clone(),
                        host_id: host_id.to_owned(),
                        dir,
                        env,
                        run_as: Some((user.uid, user.gid)),
                        kill_grace: Duration::from_secs(30),
                    }
                })
                .collect();
            dirs.sort();
            dirs.dedup();
            plans.push(PoolPlan {
                spec: PoolSpec {
                    name: name.clone(),
                    scope,
                    name_prefix: prefix,
                    host_id: host_id.to_owned(),
                    slots,
                    policy: self.version_policy(),
                    timing: Timing::default(),
                },
                runner_group: pool.runner_group.clone(),
                token_file: pool.auth.token_file.clone().unwrap_or_default(),
                user,
                dirs,
                require_tools: pool.require_tools.clone(),
            });
        }
        if problems.is_empty() {
            Ok(plans)
        } else {
            Err(problems)
        }
    }
}

/// A slot's whole environment (SPEC §9): built from scratch, never
/// inherited. Cache directories it points at are added to `dirs`.
fn slot_env(
    pool: &PoolConfig,
    user: &JobUser,
    pool_dir: &Path,
    n: u32,
    dirs: &mut Vec<PathBuf>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    let mut path: Vec<String> = pool
        .path_prepend
        .iter()
        .map(|p| match p.strip_prefix("~/") {
            Some(rest) => user.home.join(rest).display().to_string(),
            None => p.clone(),
        })
        .collect();
    path.push(DEFAULT_PATH.into());
    env.insert("PATH".into(), path.join(":"));
    env.insert("HOME".into(), user.home.display().to_string());
    env.insert("USER".into(), user.name.clone());
    env.insert("LOGNAME".into(), user.name.clone());
    env.insert("LANG".into(), "C.UTF-8".into());
    for c in &pool.caches {
        let d = if c.per_slot {
            pool_dir.join("caches").join(&c.name).join(n.to_string())
        } else {
            pool_dir.join("caches").join(&c.name)
        };
        env.insert(c.env.clone(), d.display().to_string());
        dirs.push(d);
    }
    env.extend(pool.env.clone());
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_path_ends_with_the_system_s_own() {
        assert!(
            DEFAULT_PATH.ends_with("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
        );
        let homebrew = DEFAULT_PATH.starts_with("/opt/homebrew/bin:/opt/homebrew/sbin:");
        assert_eq!(homebrew, cfg!(target_os = "macos"), "{DEFAULT_PATH}");
    }

    const EXAMPLE: &str = r#"
host_id = "auto"
state_dir = "/var/lib/aule"
runner_version = "latest"
shutdown_grace = "6h"

[alerts]
command = "/usr/local/bin/notify %s"

[pools.skeptic]
scope        = { org = "SkepticDogSoftware" }
auth         = { token_file = "/etc/aule/secrets/skeptic.token" }
slots        = 5
labels       = ["skeptic-baremetal"]
runner_group = "Default"
name_prefix  = "baremetal-runner"
user         = "aule-skeptic"
env          = { JAVA_HOME = "/usr/lib/jvm/temurin-25-jdk-amd64" }
path_prepend = ["~/.cargo/bin"]
require_tools = ["git", "git-lfs", "cc", "pkg-config", "gh"]
caches = [
  { name = "cargo-target", env = "CARGO_TARGET_DIR",  per_slot = true, max_size = "20GiB" },
  { name = "toolcache",    env = "RUNNER_TOOL_CACHE", per_slot = true, max_size = "15GiB", keep_newest_per_tool = 2 },
]

[pools.web]
scope  = { repo = "OtherOrg/site" }
auth   = { token_file = "/etc/aule/secrets/web.token" }
slots  = 2
user   = "aule-web"
"#;

    struct FakeUsers;
    impl UserDb for FakeUsers {
        fn lookup(&self, name: &str) -> Option<JobUser> {
            let uid = match name {
                "aule-skeptic" => 1001,
                "aule-web" => 1002,
                _ => return None,
            };
            Some(JobUser {
                name: name.into(),
                uid,
                gid: uid,
                home: format!("/home/{name}").into(),
            })
        }
        fn current(&self) -> Option<JobUser> {
            self.lookup("aule-web")
        }
        fn group(&self, name: &str) -> Option<(u32, Vec<String>)> {
            (name == "docker").then(|| (984, Vec::new()))
        }
    }

    fn parse(s: &str) -> Config {
        toml::from_str(s).unwrap()
    }

    #[test]
    fn the_spec_example_parses_and_validates() {
        let c = parse(EXAMPLE);
        assert_eq!(c.problems(), Vec::<String>::new());
        assert_eq!(c.shutdown_grace, Duration::from_secs(21600));
        assert_eq!(c.version_policy(), VersionPolicy::Latest);
        assert_eq!(c.pools["skeptic"].caches[1].keep_newest_per_tool, Some(2));
    }

    #[test]
    fn without_generic_labels_runners_get_only_the_pool_s_own() {
        let cfg = EXAMPLE.replace(
            "labels       = [\"skeptic-baremetal\"]",
            "labels       = [\"skeptic-baremetal\"]\ngeneric_labels = false",
        );
        assert_ne!(cfg, EXAMPLE, "the example changed; update this test");
        let plans = parse(&cfg).plan("abc123", &FakeUsers).unwrap();
        let sk = plans.iter().find(|p| p.spec.name == "skeptic").unwrap();
        assert_eq!(sk.spec.slots[0].labels, ["skeptic-baremetal"]);
    }

    #[test]
    fn no_generic_labels_needs_a_label_of_its_own() {
        let cfg = EXAMPLE.replace(
            "labels       = [\"skeptic-baremetal\"]",
            "generic_labels = false",
        );
        assert_ne!(cfg, EXAMPLE, "the example changed; update this test");
        let problems = parse(&cfg).problems();
        assert!(
            problems
                .iter()
                .any(|p| p.contains("generic_labels = false needs at least one label")),
            "{problems:?}"
        );
    }

    #[test]
    fn plans_slots_with_labels_env_paths_and_users() {
        let plans = parse(EXAMPLE).plan("abc123", &FakeUsers).unwrap();
        let sk = plans.iter().find(|p| p.spec.name == "skeptic").unwrap();
        assert_eq!(sk.spec.slots.len(), 5);
        let s3 = &sk.spec.slots[2];
        assert_eq!(s3.index, 3);
        assert_eq!(s3.runner_name(7), "baremetal-runner-3-abc123-7");
        assert_eq!(s3.dir, Path::new("/var/lib/aule/pools/skeptic/slots/3"));
        assert_eq!(s3.run_as, Some((1001, 1001)));
        let want = default_labels(std::env::consts::OS, std::env::consts::ARCH);
        assert_eq!(s3.labels[..3], want[..]);
        assert_eq!(s3.labels[3], "skeptic-baremetal");
        assert_eq!(
            s3.env["PATH"],
            format!("/home/aule-skeptic/.cargo/bin:{DEFAULT_PATH}")
        );
        assert_eq!(s3.env["HOME"], "/home/aule-skeptic");
        assert_eq!(s3.env["JAVA_HOME"], "/usr/lib/jvm/temurin-25-jdk-amd64");
        assert_eq!(
            s3.env["CARGO_TARGET_DIR"],
            "/var/lib/aule/pools/skeptic/caches/cargo-target/3"
        );
        assert!(
            sk.dirs
                .contains(&"/var/lib/aule/pools/skeptic/caches/toolcache/5".into())
        );

        let web = plans.iter().find(|p| p.spec.name == "web").unwrap();
        assert_eq!(
            web.spec.scope,
            Scope::Repo {
                owner: "OtherOrg".into(),
                repo: "site".into()
            }
        );
        assert_eq!(web.spec.name_prefix, "aule-web");
    }

    #[test]
    fn unknown_keys_are_errors() {
        let e = toml::from_str::<Config>(
            "[pools.a]\nscope = { org = \"x\" }\nauth = { token_file = \"/t\" }\nslots = 1\nlabls = [\"x\"]\n",
        );
        assert!(e.unwrap_err().to_string().contains("labls"));
    }

    #[test]
    fn reports_every_problem_at_once() {
        let c = parse(
            r#"
host_id = "nope"
runner_version = "newest"
state_dir = "relative"
[pools.Bad_Name]
scope = { org = "a", repo = "b/c" }
auth = { app_id = 1, installation_id = 2, key_file = "/k" }
slots = 0
labels = ["has space"]
env = { PATH = "/x", ACTIONS_RUNNER_INPUT_JITCONFIG = "y" }
[pools.two]
scope = { repo = "nope" }
auth = { token_file = "/t" }
slots = 1
name_prefix = "aule-Bad_Name"
"#,
        );
        let p = c.problems().join("\n");
        for needle in [
            "host_id",
            "runner_version",
            "state_dir",
            "pool names",
            "exactly one of org or repo",
            "GitHub App auth arrives in v0.2",
            "slots = 0",
            "\"has space\"",
            "env.PATH",
            "env.ACTIONS_RUNNER_INPUT_JITCONFIG",
            "\"owner/name\"",
            "name_prefix \"aule-Bad_Name\"",
        ] {
            assert!(p.contains(needle), "missing {needle:?} in:\n{p}");
        }
    }

    #[test]
    fn colliding_name_prefixes_are_rejected() {
        let c = parse(
            r#"
[pools.a]
scope = { org = "x" }
auth = { token_file = "/t" }
slots = 1
name_prefix = "same"
[pools.b]
scope = { org = "y" }
auth = { token_file = "/t" }
slots = 1
name_prefix = "same"
"#,
        );
        assert!(
            c.problems().iter().any(|p| p.contains("collide")),
            "{:?}",
            c.problems()
        );
    }

    #[test]
    fn a_pool_group_becomes_the_jobs_primary_group() {
        let c = parse(
            "[pools.a]\nscope = { org = \"x\" }\nauth = { token_file = \"/t\" }\nslots = 1\nuser = \"aule-web\"\ngroup = \"docker\"\n",
        );
        let plans = c.plan("abc123", &FakeUsers).unwrap();
        assert_eq!(plans[0].spec.slots[0].run_as, Some((1002, 984)));
        let c = parse(
            "[pools.a]\nscope = { org = \"x\" }\nauth = { token_file = \"/t\" }\nslots = 1\ngroup = \"nogroup-xyz\"\n",
        );
        assert!(c.plan("abc123", &FakeUsers).unwrap_err()[0].contains("doesn't exist"));
    }

    #[test]
    fn a_missing_user_is_a_plan_error() {
        let c = parse(
            "[pools.a]\nscope = { org = \"x\" }\nauth = { token_file = \"/t\" }\nslots = 1\nuser = \"ghost\"\n",
        );
        let e = c.plan("abc123", &FakeUsers).unwrap_err();
        assert!(e[0].contains("\"ghost\" doesn't exist"), "{e:?}");
    }

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("30m").unwrap(), Duration::from_mins(30));
        assert_eq!(parse_duration("2d").unwrap(), Duration::from_hours(48));
        assert_eq!(parse_duration("45").unwrap(), Duration::from_secs(45));
        assert!(parse_duration("6 hours").is_err());
        assert!(parse_duration("h").is_err());
    }

    #[test]
    fn host_id_is_created_once_and_then_stable() {
        let dir = std::env::temp_dir().join(format!("aule-hostid-{}", std::process::id()));
        let a = load_or_create_host_id(&dir).unwrap();
        let b = load_or_create_host_id(&dir).unwrap();
        std::fs::write(dir.join("host-id"), "garbage\n").unwrap();
        let bad = load_or_create_host_id(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(is_host_id(&a) && a == b);
        assert!(bad.is_err());
    }
}
