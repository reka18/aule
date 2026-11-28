//! Live check of the GitHub client against a repo you administer:
//!
//! ```text
//! AULE_TOKEN=$(gh auth token) cargo run --example smoke -- owner/repo
//! ```
//!
//! Registers a JIT runner (never started) in that repo and deletes it again.
//! Use a repo with no workflows, so nothing can be queued onto the runner.

use aule::github::{Client, JitRequest, Scope};
use aule::secret::Secret;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let repo = std::env::args().nth(1).ok_or("usage: smoke owner/repo")?;
    let (owner, name) = repo.split_once('/').ok_or("expected owner/repo")?;
    let scope = Scope::Repo {
        owner: owner.into(),
        repo: name.into(),
    };
    let gh = Client::new(Secret::new(std::env::var("AULE_TOKEN")?))?;

    let who = gh.token_info().await?;
    println!(
        "token: {} ({:?}), scopes {:?}, expires {:?}",
        who.login, who.kind, who.scopes, who.expires
    );

    let rel = gh.latest_runner_release().await?;
    println!(
        "latest runner: {} ({} checksums, linux-x64 {})",
        rel.version,
        rel.sha256.len(),
        rel.sha256.get("linux-x64").map_or("missing", |s| &s[..12])
    );

    println!("runners before: {}", gh.list_runners(&scope).await?.len());
    let jit = gh
        .generate_jit_config(
            &scope,
            &JitRequest {
                name: "aule-smoke".into(),
                runner_group_id: 1,
                labels: vec!["self-hosted".into(), "aule-smoke".into()],
                work_folder: "_work".into(),
            },
        )
        .await?;
    println!(
        "jit runner {} '{}' labels {:?}, config {}",
        jit.runner.id,
        jit.runner.name,
        jit.runner
            .labels
            .iter()
            .map(|l| l.name.as_str())
            .collect::<Vec<_>>(),
        jit.encoded_jit_config
    );
    let listed = gh.list_runners(&scope).await?;
    println!(
        "runners during: {} (found ours: {})",
        listed.len(),
        listed.iter().any(|r| r.id == jit.runner.id)
    );
    gh.delete_runner(&scope, jit.runner.id).await?;
    gh.delete_runner(&scope, jit.runner.id).await?; // already gone: still Ok
    println!("runners after: {}", gh.list_runners(&scope).await?.len());
    Ok(())
}
