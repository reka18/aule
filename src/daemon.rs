//! `aule run`: the daemon (SPEC §5, §6, §8). It runs every pool in
//! `aule.toml`, answers the control socket, and shuts down without
//! cutting off jobs.
//!
//! Shutdown: the first signal drains every pool (idle runners stop, busy
//! ones finish their job). A second signal, or `shutdown_grace` passing,
//! forces the rest.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UnixListener;
use tokio::sync::{Mutex, watch};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::config::{self, Config, PoolPlan, SystemUsers, UserDb};
use crate::github::{Client, Scope};
use crate::ipc::{self, PoolStatus, Request, Response, SlotStatus, StatusReport};
use crate::runner::dist::{self, Store};
use crate::secret::Secret;
use crate::slot::{Phase, Stop};
use crate::supervisor::{Health, Pool, Stats};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Config(#[from] config::Error),
    #[error("{0}")]
    Setup(String),
    #[error(transparent)]
    Dist(#[from] dist::Error),
    #[error("I/O at {path}: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

fn io(path: &Path) -> impl FnOnce(std::io::Error) -> Error + '_ {
    move |source| Error::Io {
        path: path.to_owned(),
        source,
    }
}

struct PoolHandle {
    pool: Arc<Pool<Client>>,
    stop: watch::Sender<Stop>,
    task: Option<JoinHandle<Stats>>,
}

impl PoolHandle {
    fn start(&mut self) {
        let (tx, rx) = watch::channel(Stop::Run);
        self.stop = tx;
        let pool = Arc::clone(&self.pool);
        self.task = Some(tokio::spawn(async move { pool.run(rx).await }));
    }

    fn running(&self) -> bool {
        self.task.as_ref().is_some_and(|t| !t.is_finished())
    }

    fn state(&self) -> &'static str {
        match (self.running(), *self.stop.borrow()) {
            (false, _) => "drained",
            (true, Stop::Run) => "running",
            (true, _) => "draining",
        }
    }
}

struct Daemon {
    host_id: String,
    pools: Mutex<BTreeMap<String, PoolHandle>>,
}

/// Runs the daemon until `shutdown` has been signalled and every pool has
/// stopped. Each increment of `shutdown` is one signal (SIGTERM or SIGINT).
pub async fn run(config_path: &Path, mut shutdown: watch::Receiver<u32>) -> Result<(), Error> {
    let cfg = Config::load(config_path)?;
    std::fs::create_dir_all(&cfg.state_dir).map_err(io(&cfg.state_dir))?;
    let host_id = if cfg.host_id == "auto" {
        config::load_or_create_host_id(&cfg.state_dir).map_err(io(&cfg.state_dir))?
    } else {
        cfg.host_id.clone()
    };
    let pools = start_pools(&cfg, &host_id).await?;

    let daemon = Arc::new(Daemon {
        host_id,
        pools: Mutex::new(pools),
    });
    let listener = bind_socket(&cfg.socket, nix::unistd::geteuid().is_root())?;
    info!(socket = %cfg.socket.display(), "listening for control requests");
    // Under systemd (Type=notify), `systemctl start` returns once pools are
    // started and the socket answers. Outside systemd this does nothing.
    let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Ready]);

    let mut signals = 0;
    let mut force_at: Option<tokio::time::Instant> = None;
    loop {
        if signals > 0 && all_stopped(&daemon).await {
            break;
        }
        let deadline =
            force_at.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let d = Arc::clone(&daemon);
                    tokio::spawn(async move {
                        if let Err(e) = ipc::serve_one(stream, |req| handle(&d, req)).await {
                            warn!("control request failed: {e}");
                        }
                    });
                }
                Err(e) => warn!("control socket accept: {e}"),
            },
            changed = shutdown.changed() => {
                let n = if changed.is_ok() { *shutdown.borrow() } else { signals + 1 };
                if n > signals {
                    signals = n;
                    if signals == 1 {
                        info!(grace = ?cfg.shutdown_grace, "shutting down: draining all pools");
                        let _ = sd_notify::notify(false, &[sd_notify::NotifyState::Stopping]);
                        drain_all(&daemon, false).await;
                        force_at = Some(tokio::time::Instant::now() + cfg.shutdown_grace);
                    } else {
                        warn!("second signal: stopping now, cutting off running jobs");
                        drain_all(&daemon, true).await;
                    }
                }
            },
            () = tokio::time::sleep_until(deadline), if force_at.is_some() => {
                warn!("shutdown_grace passed: stopping now, cutting off running jobs");
                drain_all(&daemon, true).await;
                force_at = None;
            },
            () = tokio::time::sleep(Duration::from_millis(250)), if signals > 0 => {}
        }
    }
    let _ = std::fs::remove_file(&cfg.socket);
    info!("all pools stopped");
    Ok(())
}

/// Plans every pool, checks it can run, resolves its runner group, makes
/// its directories, and starts it.
async fn start_pools(cfg: &Config, host_id: &str) -> Result<BTreeMap<String, PoolHandle>, Error> {
    let plans = cfg
        .plan(host_id, &SystemUsers)
        .map_err(|p| Error::Setup(p.join("\n")))?;
    let root = nix::unistd::geteuid().is_root();
    let me = SystemUsers
        .current()
        .ok_or_else(|| Error::Setup("can't look up aulë's own user".into()))?;

    let store = Store::with(
        cfg.state_dir.join("runner"),
        dist::current_platform()?,
        &cfg.download_url,
    );
    let mut pools = BTreeMap::new();
    for mut plan in plans {
        let name = plan.spec.name.clone();
        if !root && plan.user.uid != me.uid {
            return Err(Error::Setup(format!(
                "pools.{name}: runs jobs as {:?}, which needs aulë to run as root",
                plan.user.name
            )));
        }
        let client = Client::with_base(&cfg.api_url, read_token(&plan)?)
            .map_err(|e| Error::Setup(format!("pools.{name}: {e}")))?;
        let group_id = resolve_runner_group(&client, &plan).await?;
        for s in &mut plan.spec.slots {
            s.runner_group_id = group_id;
            if !root {
                s.run_as = None; // jobs run as aulë's own user
            }
        }
        make_dirs(&plan, root)?;
        info!(pool = %name, slots = plan.spec.slots.len(), user = %plan.user.name, runner_group = group_id, "starting pool");
        let (stop, _) = watch::channel(Stop::Run);
        let mut handle = PoolHandle {
            pool: Arc::new(Pool::new(plan.spec, client, store.clone())),
            stop,
            task: None,
        };
        handle.start();
        pools.insert(name, handle);
    }
    Ok(pools)
}

fn read_token(plan: &PoolPlan) -> Result<Secret, Error> {
    let path = &plan.token_file;
    let meta = std::fs::metadata(path).map_err(io(path))?;
    if std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o077 != 0 {
        warn!(pool = %plan.spec.name, file = %path.display(), "token file is readable by other users; chmod 600 it");
    }
    let token = std::fs::read_to_string(path)
        .map_err(io(path))?
        .trim()
        .to_owned();
    if token.is_empty() {
        return Err(Error::Setup(format!(
            "pools.{}: {} is empty",
            plan.spec.name,
            path.display()
        )));
    }
    Ok(Secret::new(token))
}

/// The runner group's id: looked up by name for an org; 1 for a repo,
/// which has no groups.
async fn resolve_runner_group(client: &Client, plan: &PoolPlan) -> Result<u64, Error> {
    let name = &plan.spec.name;
    match &plan.spec.scope {
        Scope::Repo { .. } if plan.runner_group.eq_ignore_ascii_case("default") => Ok(1),
        Scope::Repo { .. } => Err(Error::Setup(format!(
            "pools.{name}: repo-scoped runners have no runner groups; remove runner_group"
        ))),
        Scope::Org(org) => {
            let groups = client.list_runner_groups(org).await.map_err(|e| {
                Error::Setup(format!(
                    "pools.{name}: can't list runner groups of {org}: {e}"
                ))
            })?;
            groups
                .iter()
                .find(|g| g.name.eq_ignore_ascii_case(&plan.runner_group))
                .map(|g| g.id)
                .ok_or_else(|| {
                    let names: Vec<_> = groups.iter().map(|g| g.name.as_str()).collect();
                    Error::Setup(format!(
                        "pools.{name}: {org} has no runner group {:?} (it has: {})",
                        plan.runner_group,
                        names.join(", ")
                    ))
                })
        }
    }
}

/// Creates the pool's directories. Slot directories stay aulë's; caches
/// belong to the job user, who writes them.
fn make_dirs(plan: &PoolPlan, root: bool) -> Result<(), Error> {
    for d in &plan.dirs {
        std::fs::create_dir_all(d).map_err(io(d))?;
        let is_cache = d.components().any(|c| c.as_os_str() == "caches");
        if root && is_cache {
            std::os::unix::fs::chown(d, Some(plan.user.uid), Some(plan.user.gid)).map_err(io(d))?;
        }
    }
    Ok(())
}

fn bind_socket(path: &Path, root: bool) -> Result<UnixListener, Error> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(io(dir))?;
    }
    if path.exists() {
        // A stale socket from an earlier run; a live daemon would answer.
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(Error::Setup(format!(
                "another aulë is already listening on {}",
                path.display()
            )));
        }
        std::fs::remove_file(path).map_err(io(path))?;
    }
    let listener = UnixListener::bind(path).map_err(io(path))?;
    // Root: readable by group `aule`, so its members can run `aule status`.
    // Otherwise only aulë's own user.
    let mode = if root { 0o660 } else { 0o600 };
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
        .map_err(io(path))?;
    if root && let Ok(Some(g)) = nix::unistd::Group::from_name("aule") {
        let _ = std::os::unix::fs::chown(path, None, Some(g.gid.as_raw()));
    }
    Ok(listener)
}

async fn all_stopped(d: &Daemon) -> bool {
    d.pools.lock().await.values().all(|h| !h.running())
}

async fn drain_all(d: &Daemon, force: bool) {
    for h in d.pools.lock().await.values() {
        h.stop
            .send_replace(if force { Stop::Force } else { Stop::Drain });
    }
}

async fn handle(d: &Daemon, req: Request) -> Response {
    let mut pools = d.pools.lock().await;
    let select = |want: &Option<String>| -> Result<Vec<String>, Response> {
        match want {
            None => Ok(pools.keys().cloned().collect()),
            Some(p) if pools.contains_key(p) => Ok(vec![p.clone()]),
            Some(p) => Err(Response::Error {
                message: format!("no pool named {p:?}"),
            }),
        }
    };
    match req {
        Request::Status => Response::Status(StatusReport {
            version: env!("CARGO_PKG_VERSION").into(),
            host_id: d.host_id.clone(),
            pools: pools.iter().map(|(name, h)| pool_status(name, h)).collect(),
        }),
        Request::Drain { pool, force } => match select(&pool) {
            Err(r) => r,
            Ok(names) => {
                for n in &names {
                    pools[n]
                        .stop
                        .send_replace(if force { Stop::Force } else { Stop::Drain });
                }
                info!(pools = ?names, force, "drain requested");
                Response::Ok {
                    message: format!(
                        "{} {}: idle slots stop now, {}",
                        if force { "force-stopping" } else { "draining" },
                        names.join(", "),
                        if force {
                            "running jobs are cut off"
                        } else {
                            "busy ones after their job"
                        }
                    ),
                }
            }
        },
        Request::Resume { pool } => match select(&pool) {
            Err(r) => r,
            Ok(names) => {
                let mut started = Vec::new();
                for n in &names {
                    let h = pools.get_mut(n).expect("selected");
                    if !h.running() {
                        h.start();
                        started.push(n.clone());
                    }
                }
                info!(pools = ?started, "resumed");
                Response::Ok {
                    message: if started.is_empty() {
                        "nothing to resume: those pools are running (or still draining)".into()
                    } else {
                        format!("resumed {}", started.join(", "))
                    },
                }
            }
        },
    }
}

fn pool_status(name: &str, h: &PoolHandle) -> PoolStatus {
    let (health, reasons) = match &*h.pool.health().borrow() {
        Health::Up => ("up", vec![]),
        Health::Degraded(r) => ("degraded", r.clone()),
        Health::Down(r) => ("down", r.clone()),
    };
    let stats = h.pool.stats();
    let running = h.running();
    let slots = h
        .pool
        .phases()
        .into_iter()
        .map(|(index, phase)| {
            let (phase, runner, job) = match phase {
                _ if !running => ("stopped", None, None),
                Phase::Preparing => ("preparing", None, None),
                Phase::Registering => ("registering", None, None),
                Phase::Idle { runner } => ("idle", Some(runner), None),
                Phase::Busy { runner, job } => ("busy", Some(runner), Some(job)),
                Phase::CleaningUp => ("cleaning-up", None, None),
            };
            SlotStatus {
                index,
                phase: phase.into(),
                runner,
                job,
            }
        })
        .collect();
    PoolStatus {
        name: name.to_owned(),
        state: h.state().into(),
        health: health.into(),
        reasons,
        jobs: stats.jobs,
        crashes: stats.crashes,
        errors: stats.errors,
        slots,
    }
}

/// Logs a fatal start-up error the way systemd shows it best: one line.
pub fn report(e: &Error) {
    error!("{e}");
}
