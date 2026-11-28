//! Live check of one slot cycle with a real runner and a real job:
//!
//! ```text
//! AULE_TOKEN=$(gh auth token) cargo run --example slot_live -- owner/repo <store-dir> <slot-dir>
//! ```
//!
//! Registers a JIT runner labelled `aule-live` in owner/repo, runs it until
//! it has taken one job (or 10 minutes pass), and prints the outcome. Push a
//! workflow with `runs-on: [self-hosted, aule-live]` once it says "idle".

use std::collections::BTreeMap;
use std::time::Duration;

use aule::github::{Client, Scope};
use aule::runner::dist::Store;
use aule::secret::Secret;
use aule::slot::{Phase, Slot, SlotSpec, Stop};
use tokio::sync::watch;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let usage = "usage: slot_live owner/repo <store-dir> <slot-dir>";
    let repo = args.next().ok_or(usage)?;
    let store_dir = args.next().ok_or(usage)?;
    let slot_dir = args.next().ok_or(usage)?;
    let (owner, name) = repo.split_once('/').ok_or("expected owner/repo")?;
    let gh = Client::new(Secret::new(std::env::var("AULE_TOKEN")?))?;

    let store = Store::new(&store_dir)?;
    let install = store.ensure(&gh.latest_runner_release().await?).await?;
    let mut env = BTreeMap::new();
    env.insert("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into());
    env.insert("LANG".into(), "C.UTF-8".into());
    env.insert("HOME".into(), format!("{slot_dir}/home"));
    std::fs::create_dir_all(format!("{slot_dir}/home"))?;
    let spec = SlotSpec {
        pool: "live".into(),
        index: 1,
        scope: Scope::Repo {
            owner: owner.into(),
            repo: name.into(),
        },
        labels: ["self-hosted", "Linux", "X64", "aule-live"]
            .map(String::from)
            .to_vec(),
        runner_group_id: 1,
        name_prefix: "aule-live".into(),
        host_id: "test01".into(),
        dir: slot_dir.into(),
        env,
        run_as: None,
        kill_grace: Duration::from_secs(10),
    };
    let mut slot = Slot::new(spec, gh);
    let mut phase = slot.phase();
    tokio::spawn(async move {
        while phase.changed().await.is_ok() {
            println!("phase: {:?}", *phase.borrow());
            if matches!(*phase.borrow(), Phase::Idle { .. }) {
                println!("idle: push the workflow now");
            }
        }
    });
    let (tx, rx) = watch::channel(Stop::Run);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(600)).await;
        let _ = tx.send(Stop::Drain);
    });
    let outcome = slot.run_once(&install, rx).await?;
    println!("outcome: {outcome:?}");
    Ok(())
}
