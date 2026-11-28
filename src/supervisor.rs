//! Keeps a pool's slots cycling (SPEC §5.3): one task per slot runs cycle
//! after cycle, deciding after each one what happens next.
//!
//! | cycle ended with                  | next                                           |
//! |-----------------------------------|------------------------------------------------|
//! | a job (any result)                | start the next cycle at once                   |
//! | a crash                           | back off 1 s → 5 min, then retry               |
//! | `Outdated`                        | fetch the newest release, retry                |
//! | fatal GitHub error                | pool `down`; retry slowly until it clears (L4) |
//! | rate limit                        | wait as long as GitHub says                    |
//! | transient error                   | back off, retry                                |
//! | drain or force stop               | the slot ends                                  |
//!
//! At start, offline registrations this machine left behind are deleted.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;
use tracing::{info, warn};

use crate::github::{self, Client, Runner, RunnerRelease, Scope};
use crate::runner::dist::{self, Installed, Store};
use crate::slot::{self, Outcome, Phase, Registrar, Slot, SlotSpec, Stop};

/// The GitHub calls a pool makes, beyond a slot's.
pub trait PoolApi: Registrar + Clone + 'static {
    fn list_runners(
        &self,
        scope: &Scope,
    ) -> impl Future<Output = github::Result<Vec<Runner>>> + Send;
    fn latest_runner_release(&self) -> impl Future<Output = github::Result<RunnerRelease>> + Send;
    fn runner_release(
        &self,
        version: &str,
    ) -> impl Future<Output = github::Result<RunnerRelease>> + Send;
}

impl PoolApi for Client {
    async fn list_runners(&self, scope: &Scope) -> github::Result<Vec<Runner>> {
        Client::list_runners(self, scope).await
    }
    async fn latest_runner_release(&self) -> github::Result<RunnerRelease> {
        Client::latest_runner_release(self).await
    }
    async fn runner_release(&self, version: &str) -> github::Result<RunnerRelease> {
        Client::runner_release(self, version).await
    }
}

/// Which runner version slots run (SPEC §5.6).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionPolicy {
    /// The newest release, rechecked every `Timing::release_refresh`.
    Latest,
    /// Exactly this version. If GitHub deprecates it, the pool goes down.
    Pinned(String),
}

#[derive(Debug, Clone, Copy)]
pub struct Timing {
    pub backoff_min: Duration,
    pub backoff_max: Duration,
    /// How often to retry after a fatal error (bad token, unknown org).
    pub fatal_retry: Duration,
    pub release_refresh: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            backoff_min: Duration::from_secs(1),
            backoff_max: Duration::from_secs(300),
            fatal_retry: Duration::from_secs(300),
            release_refresh: Duration::from_hours(6),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PoolSpec {
    pub name: String,
    pub scope: Scope,
    /// Used to recognise this machine's registrations: `{name_prefix}-{slot}-{host_id}-{seq}`.
    pub name_prefix: String,
    pub host_id: String,
    pub slots: Vec<SlotSpec>,
    pub policy: VersionPolicy,
    pub timing: Timing,
}

/// `up` / `degraded` / `down`, with the reasons (SPEC §7).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Health {
    #[default]
    Up,
    /// Some slots are failing, but nothing points at the whole pool.
    Degraded(Vec<String>),
    /// A fatal problem: no slot can get a runner until it's fixed.
    Down(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Problem {
    /// Getting a runner install failed; cleared once an install succeeds.
    Install(String),
    Slot(String),
    Fatal(String),
}

/// Running counts, for `aule status` and tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Stats {
    pub jobs: u64,
    pub crashes: u64,
    pub outdated: u64,
    pub errors: u64,
    pub reconciled: u64,
}

struct Shared<A> {
    api: A,
    store: Store,
    pool: PoolSpec,
    releases: tokio::sync::Mutex<Option<(RunnerRelease, tokio::time::Instant)>>,
    problems: Mutex<BTreeMap<u32, Problem>>,
    health: watch::Sender<Health>,
    stats: Mutex<Stats>,
    phases: Mutex<BTreeMap<u32, watch::Receiver<Phase>>>,
}

/// A pool of slots on this machine.
pub struct Pool<A> {
    shared: Arc<Shared<A>>,
}

impl<A: PoolApi> Pool<A> {
    pub fn new(pool: PoolSpec, api: A, store: Store) -> Self {
        let (health, _) = watch::channel(Health::Up);
        Pool {
            shared: Arc::new(Shared {
                api,
                store,
                pool,
                releases: tokio::sync::Mutex::new(None),
                problems: Mutex::new(BTreeMap::new()),
                health,
                stats: Mutex::new(Stats::default()),
                phases: Mutex::new(BTreeMap::new()),
            }),
        }
    }

    #[must_use]
    pub fn health(&self) -> watch::Receiver<Health> {
        self.shared.health.subscribe()
    }

    #[must_use]
    pub fn stats(&self) -> Stats {
        lock(&self.shared.stats).clone()
    }

    /// Each slot's current phase, by slot index.
    #[must_use]
    pub fn phases(&self) -> BTreeMap<u32, Phase> {
        lock(&self.shared.phases)
            .iter()
            .map(|(k, v)| (*k, v.borrow().clone()))
            .collect()
    }

    /// Runs every slot until `stop` says otherwise and each slot has ended.
    pub async fn run(&self, stop: watch::Receiver<Stop>) -> Stats {
        self.reconcile().await;
        let mut tasks = tokio::task::JoinSet::new();
        for spec in self.shared.pool.slots.clone() {
            let shared = Arc::clone(&self.shared);
            let stop = stop.clone();
            tasks.spawn(async move { slot_loop(shared, spec, stop).await });
        }
        while let Some(r) = tasks.join_next().await {
            if let Err(e) = r {
                warn!(pool = %self.shared.pool.name, "slot task panicked: {e}");
            }
        }
        self.stats()
    }

    /// Deletes offline registrations this machine left behind, e.g. after
    /// aulë was killed. Online ones are reported, never touched.
    async fn reconcile(&self) {
        let s = &self.shared;
        let ours = |r: &Runner| is_ours(&r.name, &s.pool.name_prefix, &s.pool.host_id);
        match s.api.list_runners(&s.pool.scope).await {
            Ok(runners) => {
                for r in runners.iter().filter(|r| ours(r)) {
                    if r.online() {
                        warn!(pool = %s.pool.name, runner = %r.name, "a runner from an earlier aulë is still online; leaving it");
                    } else if s.api.delete_runner(&s.pool.scope, r.id).await.is_ok() {
                        info!(pool = %s.pool.name, runner = %r.name, "deleted leftover registration");
                        lock(&s.stats).reconciled += 1;
                    }
                }
            }
            Err(e) => warn!(pool = %s.pool.name, "couldn't list runners to reconcile: {e}"),
        }
    }
}

/// Locks `m`, recovering the data if a slot task panicked while holding it:
/// stats and health stay readable after a panic.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `{prefix}-{slot}-{host}-{seq}` with this pool's prefix and host.
fn is_ours(name: &str, prefix: &str, host: &str) -> bool {
    let Some(rest) = name.strip_prefix(prefix).and_then(|r| r.strip_prefix('-')) else {
        return false;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    parts.len() == 3
        && parts[1] == host
        && parts[0].bytes().all(|b| b.is_ascii_digit())
        && parts[2].bytes().all(|b| b.is_ascii_digit())
}

async fn slot_loop<A: PoolApi>(s: Arc<Shared<A>>, spec: SlotSpec, mut stop: watch::Receiver<Stop>) {
    let index = spec.index;
    let pool = s.pool.name.clone();
    let mut slot = Slot::new(spec, s.api.clone());
    lock(&s.phases).insert(index, slot.phase());
    let t = s.pool.timing;
    let mut backoff = Backoff::new(t.backoff_min, t.backoff_max);
    let mut force_refresh = false;
    let mut outdated: Option<String> = None;

    while *stop.borrow() == Stop::Run {
        let install = match current_install(&s, force_refresh).await {
            Ok(i) => i,
            Err(e) => {
                let wait = match &e {
                    InstallError::GitHub(g) => {
                        github_wait(&s, index, g, Problem::Install, &mut backoff)
                    }
                    InstallError::Dist(_) => {
                        set_problem(&s, index, Some(Problem::Install(e.to_string())));
                        backoff.next()
                    }
                };
                warn!(%pool, slot = index, "can't get a runner install: {e}");
                lock(&s.stats).errors += 1;
                wait_or_stop(&mut stop, wait).await;
                continue;
            }
        };
        force_refresh = false;
        if matches!(lock(&s.problems).get(&index), Some(Problem::Install(_))) {
            set_problem(&s, index, None);
        }
        if outdated.as_deref() == Some(install.version.as_str()) {
            let why = format!(
                "runner {} is deprecated and no newer release is available",
                install.version
            );
            set_problem(&s, index, Some(Problem::Fatal(why.clone())));
            warn!(%pool, slot = index, "{why}");
            force_refresh = true;
            wait_or_stop(&mut stop, t.fatal_retry).await;
            continue;
        }

        match slot.run_once(&install, stop.clone()).await {
            Ok(Outcome::JobDone {
                runner,
                job,
                result,
            }) => {
                info!(%pool, slot = index, %runner, %job, %result, "job finished");
                lock(&s.stats).jobs += 1;
                backoff.reset();
                outdated = None;
                set_problem(&s, index, None);
            }
            Ok(Outcome::Stopped { .. } | Outcome::CutOff { .. }) => break,
            Ok(Outcome::Outdated { runner }) => {
                warn!(%pool, slot = index, %runner, version = %install.version, "GitHub refused this runner version; fetching a newer one");
                lock(&s.stats).outdated += 1;
                outdated = Some(install.version.clone());
                force_refresh = true;
            }
            Ok(Outcome::Crashed { runner, code }) => {
                warn!(%pool, slot = index, %runner, ?code, "runner exited without a job");
                lock(&s.stats).crashes += 1;
                set_problem(
                    &s,
                    index,
                    Some(Problem::Slot(format!("runner crashed (exit {code:?})"))),
                );
                wait_or_stop(&mut stop, backoff.next()).await;
            }
            Err(slot::Error::GitHub(e)) => {
                lock(&s.stats).errors += 1;
                let wait = github_wait(&s, index, &e, Problem::Slot, &mut backoff);
                warn!(%pool, slot = index, "GitHub: {e}");
                wait_or_stop(&mut stop, wait).await;
            }
            Err(e @ slot::Error::Io { .. }) => {
                lock(&s.stats).errors += 1;
                set_problem(&s, index, Some(Problem::Slot(e.to_string())));
                warn!(%pool, slot = index, "{e}");
                wait_or_stop(&mut stop, backoff.next()).await;
            }
        }
    }
    set_problem(&s, index, None);
}

/// Records a GitHub error as the slot's problem and says how long to wait:
/// slowly after a fatal one, as told after a rate limit, otherwise backoff.
/// `other` wraps a non-fatal error's message (install or slot problem).
fn github_wait<A>(
    s: &Shared<A>,
    index: u32,
    e: &github::Error,
    other: fn(String) -> Problem,
    backoff: &mut Backoff,
) -> Duration {
    match e {
        github::Error::Fatal { .. } => {
            set_problem(s, index, Some(Problem::Fatal(e.to_string())));
            s.pool.timing.fatal_retry
        }
        github::Error::RateLimited { retry_after } => *retry_after,
        _ => {
            set_problem(s, index, Some(other(e.to_string())));
            backoff.next()
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum InstallError {
    #[error(transparent)]
    GitHub(#[from] github::Error),
    #[error(transparent)]
    Dist(#[from] dist::Error),
}

/// The install slots should run now, fetching and installing it if needed.
async fn current_install<A: PoolApi>(
    s: &Shared<A>,
    force: bool,
) -> Result<Installed, InstallError> {
    let mut cache = s.releases.lock().await;
    let fresh = cache
        .as_ref()
        .is_some_and(|(_, at)| at.elapsed() < s.pool.timing.release_refresh);
    if force || !fresh {
        let rel = match &s.pool.policy {
            VersionPolicy::Latest => s.api.latest_runner_release().await?,
            VersionPolicy::Pinned(v) => s.api.runner_release(v).await?,
        };
        *cache = Some((rel, tokio::time::Instant::now()));
    }
    let rel = cache
        .as_ref()
        .map(|(r, _)| r.clone())
        .expect("filled above");
    drop(cache);
    let installed = s.store.ensure(&rel).await?;
    // Running slots link to their install's files, so removing an old
    // version's directory never breaks a runner that's using it.
    if let Ok(removed) = s.store.prune(2, &[installed.version.as_str()]) {
        for v in removed {
            info!(pool = %s.pool.name, version = %v, "pruned old runner version");
        }
    }
    Ok(installed)
}

fn set_problem<A>(s: &Shared<A>, index: u32, p: Option<Problem>) {
    let mut problems = lock(&s.problems);
    match p {
        Some(p) => problems.insert(index, p),
        None => problems.remove(&index),
    };
    let fatal: Vec<String> = problems
        .values()
        .filter_map(|p| {
            if let Problem::Fatal(m) = p {
                Some(m.clone())
            } else {
                None
            }
        })
        .collect();
    let health = if !fatal.is_empty() {
        let mut f = fatal;
        f.dedup();
        Health::Down(f)
    } else if problems.is_empty() {
        Health::Up
    } else {
        Health::Degraded(
            problems
                .iter()
                .map(|(i, p)| {
                    format!(
                        "slot {i}: {}",
                        match p {
                            Problem::Install(m) | Problem::Slot(m) | Problem::Fatal(m) => m,
                        }
                    )
                })
                .collect(),
        )
    };
    s.health.send_if_modified(|h| {
        if *h == health {
            false
        } else {
            *h = health;
            true
        }
    });
}

/// Sleeps for `d`, returning early if the slot is told to stop.
async fn wait_or_stop(stop: &mut watch::Receiver<Stop>, d: Duration) {
    let sleep = tokio::time::sleep(d);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            () = &mut sleep => return,
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() != Stop::Run {
                    return;
                }
            }
        }
    }
}

/// Exponential backoff with up to 25 % jitter, so slots don't retry in step.
struct Backoff {
    min: Duration,
    max: Duration,
    cur: Duration,
}

impl Backoff {
    fn new(min: Duration, max: Duration) -> Self {
        Backoff { min, max, cur: min }
    }

    fn reset(&mut self) {
        self.cur = self.min;
    }

    fn next(&mut self) -> Duration {
        let base = self.cur;
        self.cur = (self.cur * 2).min(self.max);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let quarter = u32::try_from(base.as_millis() / 4)
            .unwrap_or(u32::MAX)
            .max(1);
        base + Duration::from_millis(u64::from(nanos % quarter))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_only_this_machines_runner_names() {
        assert!(is_ours("aule-3-abc123-17", "aule", "abc123"));
        assert!(
            !is_ours("aule-3-zzz999-17", "aule", "abc123"),
            "another host"
        );
        assert!(
            !is_ours("baremetal-runner-1-abc123", "aule", "abc123"),
            "another prefix"
        );
        assert!(!is_ours("aule-x-abc123-1", "aule", "abc123"));
        assert!(
            !is_ours("aule-3-abc123", "aule", "abc123"),
            "no sequence number"
        );
        assert!(
            is_ours("my-pool-2-abc123-5", "my-pool", "abc123"),
            "prefix with a dash"
        );
    }

    #[test]
    fn backoff_doubles_to_the_cap_and_resets() {
        let mut b = Backoff::new(Duration::from_millis(100), Duration::from_millis(400));
        let waits: Vec<_> = (0..4).map(|_| b.next()).collect();
        for (w, base) in waits.iter().zip([100, 200, 400, 400]) {
            assert!(
                *w >= Duration::from_millis(base) && *w <= Duration::from_millis(base * 5 / 4),
                "{waits:?}"
            );
        }
        b.reset();
        assert!(b.next() < Duration::from_millis(126));
    }
}
