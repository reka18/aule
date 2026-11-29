//! A slot's cycle against fake runners (shell scripts that print the real
//! runner's progress lines) and a fake GitHub that records calls.

// The fake implements an async trait without awaiting anything.
#![allow(clippy::unused_async_trait_impl)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aule::github::{self, JitConfig, JitRequest, Runner, Scope};
use aule::runner::dist::Installed;
use aule::secret::Secret;
use aule::slot::{Outcome, Phase, Registrar, Slot, SlotSpec, Stop};
use tokio::sync::watch;

#[derive(Default, Clone)]
struct FakeGitHub {
    calls: Arc<Mutex<Vec<String>>>,
}

impl Registrar for FakeGitHub {
    async fn generate_jit_config(&self, _: &Scope, req: &JitRequest) -> github::Result<JitConfig> {
        let mut calls = self.calls.lock().unwrap();
        calls.push(format!("jit {} {}", req.name, req.labels.join(",")));
        let id = calls.len() as u64;
        Ok(JitConfig {
            runner: Runner {
                id,
                name: req.name.clone(),
                os: None,
                status: "offline".into(),
                busy: false,
                labels: vec![],
                runner_group_id: Some(1),
            },
            encoded_jit_config: Secret::new(format!("JITCFG-{id}")),
        })
    }
    async fn delete_runner(&self, _: &Scope, id: u64) -> github::Result<()> {
        self.calls.lock().unwrap().push(format!("delete {id}"));
        Ok(())
    }
}

struct Fixture {
    _tmp: tempfile::TempDir,
    install: Installed,
    spec: SlotSpec,
    out: PathBuf,
}

/// An install whose `run.sh` is `script`, and a slot spec pointing at a temp dir.
/// The script can write to `$OUT` (a file outside the rebuilt root).
fn fixture(script: &str) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let install_dir = tmp.path().join("runner/2.338.2");
    std::fs::create_dir_all(install_dir.join("bin")).unwrap();
    write_exec(
        &install_dir.join("run.sh"),
        &format!("#!/bin/bash\n{script}\n"),
    );
    write_exec(&install_dir.join("bin/Runner.Listener"), "#!/bin/sh\n");
    std::fs::write(install_dir.join(".aule-verified"), "x").unwrap();
    let out = tmp.path().join("out.txt");
    let mut env = BTreeMap::new();
    env.insert("PATH".into(), "/usr/bin:/bin".into());
    env.insert("OUT".into(), out.display().to_string());
    let spec = SlotSpec {
        pool: "test".into(),
        index: 3,
        scope: Scope::Org("Example".into()),
        labels: ["self-hosted", "Linux", "X64", "t"]
            .map(String::from)
            .to_vec(),
        runner_group_id: 1,
        name_prefix: "aule".into(),
        host_id: "abc123".into(),
        dir: tmp.path().join("pools/test/slots/3"),
        env,
        run_as: None,
        kill_grace: Duration::from_millis(500),
    };
    Fixture {
        install: Installed {
            version: "2.338.2".into(),
            dir: install_dir,
        },
        spec,
        out,
        _tmp: tmp,
    }
}

fn write_exec(p: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

const LISTEN: &str = r#"echo "$(date -u '+%F %TZ'): Listening for Jobs""#;

#[tokio::test]
async fn a_job_runs_and_the_registration_is_cleaned_up() {
    let f = fixture(&format!(
        r#"{{ echo "args=$#"; echo "cfg=$ACTIONS_RUNNER_INPUT_JITCONFIG"; echo "path=$PATH"; echo "home=${{HOME-unset}}"; echo "pwd=$PWD"; }} > "$OUT"
{LISTEN}
echo "2026-11-28 13:26:00Z: Running job: build"
echo "2026-11-28 13:26:01Z: Job build completed with result: Succeeded"
exit 0"#
    ));
    let gh = FakeGitHub::default();
    let mut slot = Slot::new(f.spec.clone(), gh.clone());
    let (_tx, rx) = watch::channel(Stop::Run);
    let outcome = slot.run_once(&f.install, rx).await.unwrap();

    assert_eq!(
        outcome,
        Outcome::JobDone {
            runner: "aule-3-abc123-1".into(),
            job: "build".into(),
            result: "Succeeded".into()
        }
    );
    assert_eq!(
        *gh.calls.lock().unwrap(),
        ["jit aule-3-abc123-1 self-hosted,Linux,X64,t", "delete 1"]
    );
    let seen = read(&f.out);
    assert!(
        seen.contains("args=0"),
        "config must not be on the command line: {seen}"
    );
    assert!(seen.contains("cfg=JITCFG-1"), "{seen}");
    assert!(seen.contains("path=/usr/bin:/bin"), "{seen}");
    assert!(
        seen.contains("home=unset"),
        "aulë's environment leaked into the runner: {seen}"
    );
    assert!(
        // macOS reports /var/folders/... as /private/var/folders/...
        seen.contains(&format!(
            "pwd={}",
            std::fs::canonicalize(f.spec.root()).unwrap().display()
        )),
        "{seen}"
    );
    let log = read(&f.spec.dir.join("runner.log"));
    assert!(
        log.contains("[aule-3-abc123-1]") && log.contains("Running job: build"),
        "{log}"
    );
}

#[tokio::test]
async fn an_outdated_runner_is_reported_not_retried() {
    let f = fixture(
        "echo 'An error occurred: Runner version v2.333.0 is deprecated and cannot receive messages.'\nexit 0",
    );
    let gh = FakeGitHub::default();
    let (_tx, rx) = watch::channel(Stop::Run);
    let outcome = Slot::new(f.spec.clone(), gh.clone())
        .run_once(&f.install, rx)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::Outdated {
            runner: "aule-3-abc123-1".into()
        }
    );
    assert_eq!(gh.calls.lock().unwrap().last().unwrap(), "delete 1");
}

#[tokio::test]
async fn a_runner_that_dies_without_a_job_is_a_crash() {
    let f = fixture(&format!("{LISTEN}\nexit 3"));
    let (_tx, rx) = watch::channel(Stop::Run);
    let outcome = Slot::new(f.spec.clone(), FakeGitHub::default())
        .run_once(&f.install, rx)
        .await
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::Crashed {
            runner: "aule-3-abc123-1".into(),
            code: Some(3)
        }
    );
}

#[tokio::test]
async fn draining_an_idle_runner_stops_it_and_deletes_it() {
    let f = fixture(&format!(
        r#"trap 'echo "got INT" >> "$OUT"; exit 0' INT
{LISTEN}
while true; do sleep 0.05; done"#
    ));
    let gh = FakeGitHub::default();
    let mut slot = Slot::new(f.spec.clone(), gh.clone());
    let mut phase = slot.phase();
    let (tx, rx) = watch::channel(Stop::Run);
    let task = tokio::spawn({
        let install = f.install.clone();
        async move { slot.run_once(&install, rx).await }
    });
    phase
        .wait_for(|p| matches!(p, Phase::Idle { .. }))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    tx.send(Stop::Drain).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::Stopped {
            runner: Some("aule-3-abc123-1".into())
        }
    );
    assert!(read(&f.out).contains("got INT"));
    assert_eq!(gh.calls.lock().unwrap().last().unwrap(), "delete 1");
}

#[tokio::test]
async fn draining_a_busy_runner_lets_the_job_finish() {
    let f = fixture(&format!(
        r#"trap 'echo "INT during job" >> "$OUT"' INT
{LISTEN}
echo "2026-11-28 13:26:00Z: Running job: long"
sleep 1
echo "2026-11-28 13:26:01Z: Job long completed with result: Succeeded"
exit 0"#
    ));
    let mut slot = Slot::new(f.spec.clone(), FakeGitHub::default());
    let mut phase = slot.phase();
    let (tx, rx) = watch::channel(Stop::Run);
    let task = tokio::spawn({
        let install = f.install.clone();
        async move { slot.run_once(&install, rx).await }
    });
    phase
        .wait_for(|p| matches!(p, Phase::Busy { .. }))
        .await
        .unwrap();
    tx.send(Stop::Drain).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::JobDone {
            runner: "aule-3-abc123-1".into(),
            job: "long".into(),
            result: "Succeeded".into()
        }
    );
    assert!(
        !read(&f.out).contains("INT during job"),
        "drain interrupted a running job"
    );
}

#[tokio::test]
async fn a_forced_stop_kills_a_job_that_ignores_sigint() {
    let f = fixture(&format!(
        r#"trap '' INT
{LISTEN}
echo "2026-11-28 13:26:00Z: Running job: stubborn"
while true; do sleep 0.05; done"#
    ));
    let mut slot = Slot::new(f.spec.clone(), FakeGitHub::default());
    let mut phase = slot.phase();
    let (tx, rx) = watch::channel(Stop::Run);
    let task = tokio::spawn({
        let install = f.install.clone();
        async move { slot.run_once(&install, rx).await }
    });
    phase
        .wait_for(|p| matches!(p, Phase::Busy { .. }))
        .await
        .unwrap();
    let t = std::time::Instant::now();
    tx.send(Stop::Force).unwrap();
    let outcome = tokio::time::timeout(Duration::from_secs(10), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        Outcome::CutOff {
            runner: "aule-3-abc123-1".into(),
            job: "stubborn".into()
        }
    );
    assert!(
        t.elapsed() >= Duration::from_millis(400),
        "SIGKILL came before the grace period"
    );
}

#[tokio::test]
async fn processes_a_job_leaves_behind_are_killed() {
    let f = fixture(&format!(
        r#"{LISTEN}
echo "2026-11-28 13:26:00Z: Running job: leaky"
sleep 300 &
echo $! > "$OUT"
echo "2026-11-28 13:26:01Z: Job leaky completed with result: Succeeded"
exit 0"#
    ));
    let (_tx, rx) = watch::channel(Stop::Run);
    Slot::new(f.spec.clone(), FakeGitHub::default())
        .run_once(&f.install, rx)
        .await
        .unwrap();
    let pid: i32 = read(&f.out).trim().parse().unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let alive = nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok();
    assert!(!alive, "stray process {pid} survived cleanup");
}

#[tokio::test]
async fn each_cycle_gets_a_fresh_root_and_keeps_the_last_diag() {
    let f = fixture(&format!(
        r#"ls _work > "$OUT"
echo cycle > _work/leftover
mkdir -p _diag && date +%s%N > _diag/Runner_1.log
{LISTEN}
echo "2026-11-28 13:26:00Z: Running job: j"
echo "2026-11-28 13:26:01Z: Job j completed with result: Succeeded""#
    ));
    let gh = FakeGitHub::default();
    let mut slot = Slot::new(f.spec.clone(), gh.clone());
    for _ in 0..2 {
        let (_tx, rx) = watch::channel(Stop::Run);
        slot.run_once(&f.install, rx).await.unwrap();
    }
    assert_eq!(
        read(&f.out).trim(),
        "",
        "the second cycle saw the first cycle's workspace"
    );
    assert!(f.spec.dir.join("diag.prev/Runner_1.log").is_file());
    assert!(!f.spec.root().join(".aule-verified").exists());
    // Names are unique per cycle (L5).
    let calls = gh.calls.lock().unwrap();
    assert!(
        calls[0].starts_with("jit aule-3-abc123-1 ")
            && calls[2].starts_with("jit aule-3-abc123-2 "),
        "{calls:?}"
    );
    // The install itself is untouched.
    assert!(!f.install.dir.join("_work").exists());
}

#[tokio::test]
async fn a_slot_told_to_stop_before_it_starts_registers_nothing() {
    let f = fixture("exit 0");
    let gh = FakeGitHub::default();
    let (_tx, rx) = watch::channel(Stop::Drain);
    let outcome = Slot::new(f.spec.clone(), gh.clone())
        .run_once(&f.install, rx)
        .await
        .unwrap();
    assert_eq!(outcome, Outcome::Stopped { runner: None });
    assert!(gh.calls.lock().unwrap().is_empty());
}
