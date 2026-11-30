//! The `aule` command (SPEC §6).

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use aule::config::Config;
use aule::doctor::{self, Status};
use aule::ipc::{self, Request, Response, StatusReport};
use clap::{Parser, Subcommand};
use tokio::sync::watch;

#[derive(Parser)]
#[command(
    name = "aule",
    version,
    about = "Keeps self-hosted GitHub Actions runners ready on machines you own"
)]
struct Cli {
    /// The config file.
    #[arg(
        long,
        short,
        global = true,
        env = "AULE_CONFIG",
        default_value = "/etc/aule/aule.toml"
    )]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Set this machine up step by step: add a pool of runners, or check
    /// and repair the setup (run with sudo).
    Init {
        /// Read the GitHub token from this file instead of asking for it.
        /// The wizard saves its own copy under /etc/aule/secrets.
        #[arg(long)]
        token_file: Option<PathBuf>,
        /// Check this host's setup and fix what it can, without adding a pool.
        #[arg(long, conflicts_with = "token_file")]
        repair: bool,
    },
    /// Run the daemon in the foreground (what the service runs).
    Run,
    /// Show each pool's health and what each slot is doing.
    Status {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check the config, tokens, GitHub access, users and tools.
    Doctor {
        /// Check only this pool.
        #[arg(long)]
        pool: Option<String>,
    },
    /// Stop slots: idle ones now, busy ones after their job.
    Drain {
        #[arg(long)]
        pool: Option<String>,
        /// Stop busy slots too, cutting off their jobs.
        #[arg(long)]
        force: bool,
    },
    /// Start drained pools again.
    Resume {
        #[arg(long)]
        pool: Option<String>,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Init { token_file, repair } => {
            init(&cli.config, token_file.as_deref(), repair).await
        }
        Command::Run => run(&cli.config).await,
        Command::Status { json } => status(&cli.config, json).await,
        Command::Doctor { pool } => doctor_cmd(&cli.config, pool.as_deref()).await,
        Command::Drain { pool, force } => {
            control(&cli.config, Request::Drain { pool, force }).await
        }
        Command::Resume { pool } => control(&cli.config, Request::Resume { pool }).await,
    }
}

async fn init(config: &Path, token_file: Option<&Path>, repair: bool) -> ExitCode {
    let token = match token_file.map(std::fs::read_to_string).transpose() {
        Ok(t) => t.map(|t| t.trim().to_owned()),
        Err(e) => {
            eprintln!("aule: can't read the token file: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (mut prompt, host) = (aule::init::Terminal, aule::init::System);
    let done = if repair {
        aule::init::repair(&mut prompt, &host, config).await
    } else {
        aule::init::run_with_token(&mut prompt, &host, config, None, token).await
    };
    // A pool was added: init saved its own copy of the token under the
    // config's secrets folder.
    if let (Ok(done), Some(file)) = (&done, token_file)
        && !done.pool.is_empty()
    {
        println!(
            "\n{} was not deleted. Delete it if it was only there for this.",
            file.display()
        );
    }
    match done {
        Ok(done) if done.doctor_failures == 0 => ExitCode::SUCCESS,
        Ok(_) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("aule: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn run(config: &Path) -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("AULE_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        // Colors only on a terminal, not in launchd's log file or a pipe.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();
    let (tx, rx) = watch::channel(0u32);
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut int)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::interrupt()),
        ) else {
            return;
        };
        loop {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
            tx.send_modify(|n| *n += 1);
        }
    });
    match aule::daemon::run(config, rx).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            aule::daemon::report(&e);
            ExitCode::FAILURE
        }
    }
}

/// The socket path from the config, or the default if the config can't be read
/// (status and drain don't need the rest of it).
fn socket(config: &Path) -> PathBuf {
    Config::load(config).map_or_else(|_| aule::config::default_socket(), |c| c.socket)
}

async fn status(config: &Path, json: bool) -> ExitCode {
    match ipc::call(&socket(config), &Request::Status).await {
        Ok(Response::Status(report)) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
            } else {
                print_status(&report);
            }
            if report.pools.iter().any(|p| p.health == "down") {
                ExitCode::from(2)
            } else {
                ExitCode::SUCCESS
            }
        }
        Ok(other) => unexpected(&other),
        Err(e) => {
            eprintln!("aule: {e}");
            ExitCode::FAILURE
        }
    }
}

fn print_status(r: &StatusReport) {
    println!("aulë {} on host {}", r.version, r.host_id);
    for p in &r.pools {
        println!(
            "\npool {}  {} ({})  jobs {}  crashes {}  errors {}",
            p.name, p.health, p.state, p.jobs, p.crashes, p.errors
        );
        for reason in &p.reasons {
            println!("  ! {reason}");
        }
        for s in &p.slots {
            let mut line = format!("  slot {:<3} {:<12}", s.index, s.phase);
            if let Some(r) = &s.runner {
                let _ = write!(line, " {r}");
            }
            if let Some(j) = &s.job {
                let _ = write!(line, "  job {j:?}");
            }
            println!("{}", line.trim_end());
        }
    }
}

async fn doctor_cmd(config: &Path, pool: Option<&str>) -> ExitCode {
    let checks = doctor::run(config, pool, &doctor::SystemEnv).await;
    for c in &checks {
        println!("{c}");
    }
    let fails = checks.iter().filter(|c| c.status == Status::Fail).count();
    let warns = checks.iter().filter(|c| c.status == Status::Warn).count();
    println!(
        "\n{} checks: {fails} failed, {warns} warnings",
        checks.len()
    );
    if fails == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn control(config: &Path, req: Request) -> ExitCode {
    match ipc::call(&socket(config), &req).await {
        Ok(Response::Ok { message }) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Ok(other) => unexpected(&other),
        Err(e) => {
            eprintln!("aule: {e}");
            ExitCode::FAILURE
        }
    }
}

fn unexpected(r: &Response) -> ExitCode {
    match r {
        Response::Error { message } => eprintln!("aule: {message}"),
        other => eprintln!("aule: unexpected reply: {other:?}"),
    }
    ExitCode::FAILURE
}
