//! Live check of a two-slot pool with real runners and real jobs:
//!
//! ```text
//! AULE_TOKEN=$(gh auth token) cargo run --example pool_live -- owner/repo <state-dir> <jobs>
//! ```
//!
//! Registers JIT runners labelled `aule-live` in owner/repo and keeps two
//! slots cycling until `<jobs>` jobs have finished (or 10 minutes pass),
//! then drains. Push a workflow with `runs-on: [self-hosted, aule-live]`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use aule::github::{Client, Scope};
use aule::runner::dist::Store;
use aule::secret::Secret;
use aule::slot::{SlotSpec, Stop};
use aule::supervisor::{Pool, PoolSpec, Timing, VersionPolicy};
use tokio::sync::watch;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: pool_live owner/repo <state-dir> <jobs>";
    let repo = args.next().ok_or(usage)?;
    let state = std::path::PathBuf::from(args.next().ok_or(usage)?);
    let want: u64 = args.next().ok_or(usage)?.parse()?;
    let (owner, name) = repo.split_once('/').ok_or("expected owner/repo")?;
    let scope = Scope::Repo {
        owner: owner.into(),
        repo: name.into(),
    };
    let gh = Client::new(Secret::new(std::env::var("AULE_TOKEN")?))?;

    let slots = (1..=2)
        .map(|i| {
            let dir = state.join(format!("slots/{i}"));
            std::fs::create_dir_all(dir.join("home")).unwrap();
            let mut env = BTreeMap::new();
            env.insert("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into());
            env.insert("LANG".into(), "C.UTF-8".into());
            env.insert("HOME".into(), dir.join("home").display().to_string());
            SlotSpec {
                pool: "live".into(),
                index: i,
                scope: scope.clone(),
                labels: ["self-hosted", "Linux", "X64", "aule-live"]
                    .map(String::from)
                    .to_vec(),
                runner_group_id: 1,
                name_prefix: "aule-live".into(),
                host_id: "test01".into(),
                dir,
                env,
                run_as: None,
                kill_grace: Duration::from_secs(10),
            }
        })
        .collect();
    let spec = PoolSpec {
        name: "live".into(),
        scope,
        name_prefix: "aule-live".into(),
        host_id: "test01".into(),
        slots,
        policy: VersionPolicy::Latest,
        timing: Timing::default(),
    };
    let pool = Arc::new(Pool::new(spec, gh, Store::new(state.join("runner"))?));
    let (tx, rx) = watch::channel(Stop::Run);
    let run = tokio::spawn({
        let pool = Arc::clone(&pool);
        async move { pool.run(rx).await }
    });
    let started = std::time::Instant::now();
    let mut last = String::new();
    while pool.stats().jobs < want && started.elapsed() < Duration::from_secs(600) {
        let now = format!("{:?} {:?}", pool.phases(), *pool.health().borrow());
        if now != last {
            println!("{now}");
            last = now;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    tx.send(Stop::Drain)?;
    let finished = run.await?;
    println!("done: {finished:?}");
    Ok(())
}
