//! A pool's slots cycling, against a fake GitHub and fake runner releases
//! whose run.sh follows a per-slot script of behaviours.

// The fake implements async traits without awaiting anything.
#![allow(clippy::unused_async_trait_impl)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aule::github::{self, JitConfig, JitRequest, Runner, RunnerRelease, Scope};
use aule::runner::dist::Store;
use aule::secret::Secret;
use aule::slot::{Registrar, SlotSpec, Stop};
use aule::supervisor::{Health, Pool, PoolApi, PoolSpec, Timing, VersionPolicy};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PLATFORM: &str = "linux-x64";
const HOST: &str = "abc123";

#[derive(Default)]
struct State {
    next_id: u64,
    registered: BTreeMap<u64, Runner>,
    jit_names: Vec<String>,
    latest: String,
    checksums: BTreeMap<String, String>,
    fail_jit: Option<u16>,
}

#[derive(Clone, Default)]
struct FakeGitHub(Arc<Mutex<State>>);

impl FakeGitHub {
    fn runner(id: u64, name: &str, status: &str) -> Runner {
        Runner {
            id,
            name: name.into(),
            os: Some("Linux".into()),
            status: status.into(),
            busy: false,
            labels: vec![],
            runner_group_id: Some(1),
        }
    }
    fn release(&self, v: &str) -> RunnerRelease {
        let s = self.0.lock().unwrap();
        let mut sha256 = BTreeMap::new();
        sha256.insert(PLATFORM.to_owned(), s.checksums[v].clone());
        RunnerRelease {
            version: v.to_owned(),
            sha256,
        }
    }
}

impl Registrar for FakeGitHub {
    async fn generate_jit_config(&self, _: &Scope, req: &JitRequest) -> github::Result<JitConfig> {
        let mut s = self.0.lock().unwrap();
        if let Some(status) = s.fail_jit {
            return Err(github::Error::Fatal {
                status,
                message: "Bad credentials".into(),
            });
        }
        s.next_id += 1;
        let id = s.next_id;
        let r = Self::runner(id, &req.name, "online");
        s.registered.insert(id, r.clone());
        s.jit_names.push(req.name.clone());
        Ok(JitConfig {
            runner: r,
            encoded_jit_config: Secret::new(format!("cfg-{id}")),
        })
    }
    async fn delete_runner(&self, _: &Scope, id: u64) -> github::Result<()> {
        self.0.lock().unwrap().registered.remove(&id);
        Ok(())
    }
}

impl PoolApi for FakeGitHub {
    async fn list_runners(&self, _: &Scope) -> github::Result<Vec<Runner>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .registered
            .values()
            .cloned()
            .collect())
    }
    async fn latest_runner_release(&self) -> github::Result<RunnerRelease> {
        let v = self.0.lock().unwrap().latest.clone();
        Ok(self.release(&v))
    }
    async fn runner_release(&self, v: &str) -> github::Result<RunnerRelease> {
        Ok(self.release(v))
    }
}

/// run.sh for a fake release. Each cycle reads the next line of the slot's
/// `$PLAN` file (repeating the last line): job | crash | outdated | idle.
fn run_sh(always_outdated: bool) -> String {
    let pick = if always_outdated {
        "b=outdated".to_owned()
    } else {
        r#"n=$(cat "$PLAN.n" 2>/dev/null || echo 0); n=$((n+1)); echo $n > "$PLAN.n"
b=$(sed -n "${n}p" "$PLAN"); [ -z "$b" ] && b=$(tail -n 1 "$PLAN")"#
            .to_owned()
    };
    format!(
        r#"#!/bin/bash
{pick}
echo "$(basename "$PWD") $b" >> "$PLAN.log"
case $b in
  job) echo "Listening for Jobs"; echo "2026-11-28 10:00:00Z: Running job: j"; echo "2026-11-28 10:00:01Z: Job j completed with result: Succeeded";;
  crash) echo "Listening for Jobs"; exit 3;;
  outdated) echo "An error occurred: Runner version is deprecated and cannot receive messages."; exit 0;;
  idle) trap 'exit 0' INT; echo "Listening for Jobs"; while true; do sleep 0.05; done;;
esac
"#
    )
}

fn tarball(run_sh: &str) -> Vec<u8> {
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    {
        let mut b = tar::Builder::new(&mut gz);
        for (p, data) in [
            ("run.sh", run_sh.as_bytes()),
            ("bin/Runner.Listener", b"x".as_slice()),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append_data(&mut h, p, data).unwrap();
        }
        b.finish().unwrap();
    }
    gz.finish().unwrap()
}

struct Env {
    tmp: tempfile::TempDir,
    gh: FakeGitHub,
    server: MockServer,
}

impl Env {
    /// Serves version `v` (whose runner always reports "outdated" if asked) and records its checksum.
    async fn publish(&self, v: &str, always_outdated: bool) {
        let body = tarball(&run_sh(always_outdated));
        self.gh
            .0
            .lock()
            .unwrap()
            .checksums
            .insert(v.to_owned(), format!("{:x}", Sha256::digest(&body)));
        Mock::given(method("GET"))
            .and(path(format!("/v{v}/actions-runner-{PLATFORM}-{v}.tar.gz")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .mount(&self.server)
            .await;
    }

    fn plan(&self, slot: u32, lines: &[&str]) -> PathBuf {
        let p = self.tmp.path().join(format!("plan-{slot}"));
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        p
    }

    fn slot(&self, index: u32, plan: &Path) -> SlotSpec {
        let mut env = BTreeMap::new();
        env.insert("PATH".into(), "/usr/bin:/bin".into());
        env.insert("PLAN".into(), plan.display().to_string());
        SlotSpec {
            pool: "p".into(),
            index,
            scope: Scope::Org("Example".into()),
            labels: vec!["self-hosted".into()],
            runner_group_id: 1,
            name_prefix: "aule".into(),
            host_id: HOST.into(),
            dir: self.tmp.path().join(format!("slots/{index}")),
            env,
            run_as: None,
            kill_grace: Duration::from_millis(300),
        }
    }

    fn pool(&self, slots: Vec<SlotSpec>, timing: Timing) -> Pool<FakeGitHub> {
        let spec = PoolSpec {
            name: "p".into(),
            scope: Scope::Org("Example".into()),
            name_prefix: "aule".into(),
            host_id: HOST.into(),
            slots,
            policy: VersionPolicy::Latest,
            timing,
        };
        Pool::new(
            spec,
            self.gh.clone(),
            Store::with(self.tmp.path().join("runner"), PLATFORM, &self.server.uri()),
        )
    }
}

async fn env() -> Env {
    Env {
        tmp: tempfile::tempdir().unwrap(),
        gh: FakeGitHub::default(),
        server: MockServer::start().await,
    }
}

fn fast() -> Timing {
    Timing {
        backoff_min: Duration::from_millis(50),
        backoff_max: Duration::from_millis(200),
        fatal_retry: Duration::from_millis(300),
        release_refresh: Duration::from_secs(3600),
    }
}

async fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for: {what}");
}

#[tokio::test]
async fn slots_keep_cycling_until_drained_and_leave_no_registrations() {
    let e = env().await;
    e.publish("2.338.2", false).await;
    e.gh.0.lock().unwrap().latest = "2.338.2".into();
    let (p1, p2) = (e.plan(1, &["job"]), e.plan(2, &["job"]));
    let pool = Arc::new(e.pool(vec![e.slot(1, &p1), e.slot(2, &p2)], fast()));
    let (tx, rx) = watch::channel(Stop::Run);
    let run = tokio::spawn({
        let pool = Arc::clone(&pool);
        async move { pool.run(rx).await }
    });
    wait_until("6 jobs", || pool.stats().jobs >= 6).await;
    tx.send(Stop::Drain).unwrap();
    let stats = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap();
    assert!(stats.jobs >= 6 && stats.crashes == 0, "{stats:?}");
    let s = e.gh.0.lock().unwrap();
    assert!(
        s.registered.is_empty(),
        "registrations left: {:?}",
        s.registered
    );
    let mut names = s.jit_names.clone();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), s.jit_names.len(), "a runner name was reused");
    assert_eq!(*pool.health().borrow(), Health::Up);
}

#[tokio::test]
async fn a_crashing_slot_backs_off_and_recovers() {
    let e = env().await;
    e.publish("2.338.2", false).await;
    e.gh.0.lock().unwrap().latest = "2.338.2".into();
    let plan = e.plan(1, &["crash", "crash", "crash", "job"]);
    let pool = Arc::new(e.pool(vec![e.slot(1, &plan)], fast()));
    let mut health = pool.health();
    let (tx, rx) = watch::channel(Stop::Run);
    let started = std::time::Instant::now();
    let run = tokio::spawn({
        let pool = Arc::clone(&pool);
        async move { pool.run(rx).await }
    });
    health
        .wait_for(|h| matches!(h, Health::Degraded(_)))
        .await
        .unwrap();
    wait_until("a job after the crashes", || pool.stats().jobs >= 1).await;
    // Backoff 50 + 100 + 200 ms (each up to +25 %) before the job.
    assert!(
        started.elapsed() >= Duration::from_millis(350),
        "no backoff: {:?}",
        started.elapsed()
    );
    health.wait_for(|h| *h == Health::Up).await.unwrap();
    tx.send(Stop::Drain).unwrap();
    let stats = run.await.unwrap();
    assert_eq!(stats.crashes, 3, "{stats:?}");
}

#[tokio::test]
async fn an_outdated_runner_makes_the_pool_fetch_the_newer_release() {
    let e = env().await;
    e.publish("2.338.2", true).await; // GitHub refuses this one
    e.publish("2.339.0", false).await;
    e.gh.0.lock().unwrap().latest = "2.338.2".into();
    let plan = e.plan(1, &["job"]);
    let pool = Arc::new(e.pool(vec![e.slot(1, &plan)], fast()));
    let mut health = pool.health();
    let (tx, rx) = watch::channel(Stop::Run);
    let run = tokio::spawn({
        let pool = Arc::clone(&pool);
        async move { pool.run(rx).await }
    });
    wait_until("an outdated report", || pool.stats().outdated >= 1).await;
    // No newer release yet: the pool says so instead of looping on the old binary.
    health
        .wait_for(|h| matches!(h, Health::Down(r) if r[0].contains("deprecated")))
        .await
        .unwrap();
    e.gh.0.lock().unwrap().latest = "2.339.0".into();
    wait_until("a job on the new version", || pool.stats().jobs >= 1).await;
    health.wait_for(|h| *h == Health::Up).await.unwrap();
    tx.send(Stop::Drain).unwrap();
    run.await.unwrap();
    let store = Store::with(e.tmp.path().join("runner"), PLATFORM, "http://unused");
    assert!(store.get("2.339.0").is_some());
}

#[tokio::test]
async fn a_dead_token_takes_the_pool_down_without_spinning_and_it_recovers() {
    let e = env().await;
    e.publish("2.338.2", false).await;
    {
        let mut s = e.gh.0.lock().unwrap();
        s.latest = "2.338.2".into();
        s.fail_jit = Some(401);
    }
    let plan = e.plan(1, &["job"]);
    let pool = Arc::new(e.pool(vec![e.slot(1, &plan)], fast()));
    let mut health = pool.health();
    let (tx, rx) = watch::channel(Stop::Run);
    let run = tokio::spawn({
        let pool = Arc::clone(&pool);
        async move { pool.run(rx).await }
    });
    health
        .wait_for(|h| matches!(h, Health::Down(r) if r[0].contains("Bad credentials")))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    let errors = pool.stats().errors;
    assert!(
        (1..=4).contains(&errors),
        "retried {errors} times in 0.7 s with a 0.3 s fatal_retry"
    );
    e.gh.0.lock().unwrap().fail_jit = None; // token fixed
    wait_until("a job after the fix", || pool.stats().jobs >= 1).await;
    health.wait_for(|h| *h == Health::Up).await.unwrap();
    tx.send(Stop::Drain).unwrap();
    run.await.unwrap();
}

#[tokio::test]
async fn start_up_deletes_only_this_machines_offline_leftovers() {
    let e = env().await;
    e.publish("2.338.2", false).await;
    {
        let mut s = e.gh.0.lock().unwrap();
        s.latest = "2.338.2".into();
        s.next_id = 100;
        for (id, name, status) in [
            (1, "aule-1-abc123-7", "offline"),           // ours, stale: delete
            (2, "aule-2-abc123-3", "online"),            // ours, still alive: leave
            (3, "aule-1-zzz999-7", "offline"),           // another machine: leave
            (4, "baremetal-runner-1-abc123", "offline"), // not aulë: leave
        ] {
            s.registered
                .insert(id, FakeGitHub::runner(id, name, status));
        }
    }
    let plan = e.plan(1, &["idle"]);
    let pool = e.pool(vec![e.slot(1, &plan)], fast());
    let (_tx, rx) = watch::channel(Stop::Drain); // reconcile, then stop
    let stats = pool.run(rx).await;
    assert_eq!(stats.reconciled, 1);
    let left: Vec<u64> = e.gh.0.lock().unwrap().registered.keys().copied().collect();
    assert_eq!(left, [2, 3, 4]);
}

#[tokio::test]
async fn draining_waits_for_busy_slots_and_stops_idle_ones() {
    let e = env().await;
    e.publish("2.338.2", false).await;
    e.gh.0.lock().unwrap().latest = "2.338.2".into();
    let (p1, p2) = (e.plan(1, &["idle"]), e.plan(2, &["idle"]));
    let pool = Arc::new(e.pool(vec![e.slot(1, &p1), e.slot(2, &p2)], fast()));
    let (tx, rx) = watch::channel(Stop::Run);
    let run = tokio::spawn({
        let pool = Arc::clone(&pool);
        async move { pool.run(rx).await }
    });
    wait_until("both slots idle", || {
        pool.phases()
            .values()
            .filter(|p| matches!(p, aule::slot::Phase::Idle { .. }))
            .count()
            == 2
    })
    .await;
    tx.send(Stop::Drain).unwrap();
    let stats = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stats.jobs, 0);
    assert!(e.gh.0.lock().unwrap().registered.is_empty());
}
