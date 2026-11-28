//! Live check of the runner store: installs the latest actions/runner release
//! into the directory given, verifying its published SHA-256.
//!
//! ```text
//! cargo run --example install_runner -- /tmp/aule-runner-store
//! ```

use aule::github::Client;
use aule::runner::dist::Store;
use aule::secret::Secret;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::args()
        .nth(1)
        .ok_or("usage: install_runner <dir>")?;
    let token = std::env::var("AULE_TOKEN").unwrap_or_default();
    let gh = Client::new(Secret::new(token))?;
    let release = gh.latest_runner_release().await?;
    let store = Store::new(&root)?;
    let t = std::time::Instant::now();
    let installed = store.ensure(&release).await?;
    println!(
        "installed {} at {} in {:.1?}",
        installed.version,
        installed.dir.display(),
        t.elapsed()
    );
    let t = std::time::Instant::now();
    store.ensure(&release).await?;
    println!("second ensure (no download) took {:.1?}", t.elapsed());
    println!(
        "verified marker: {}",
        std::fs::read_to_string(installed.dir.join(".aule-verified"))?.trim()
    );
    Ok(())
}
