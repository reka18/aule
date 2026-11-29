//! One slot's lifecycle (SPEC §5.2): PREPARE → `REQUEST_JIT` → RUNNING → CLEANUP.
//!
//! [`Slot::run_once`] runs exactly one cycle: one single-use runner, which
//! takes at most one job. Looping, backoff and crash recovery belong to the
//! supervisor; this module makes a single cycle correct and leave nothing
//! behind.
//!
//! Directory layout for slot N of pool P (`dir` below):
//!
//! ```text
//! {dir}/root/        rebuilt every cycle: hard links into the verified install,
//!                    plus whatever the runner writes (.runner, .credentials, _diag, _work)
//! {dir}/diag.prev/   the previous cycle's _diag, kept for debugging
//! {dir}/runner.log   the runner's stdout and stderr, appended per cycle
//! ```

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use nix::sys::signal::{Signal, killpg};
use nix::unistd::Pid;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};

use crate::github::{self, Client, JitConfig, JitRequest, Scope};
use crate::runner::dist::Installed;

/// The GitHub calls a slot makes, so tests can supply a fake.
pub trait Registrar: Send + Sync {
    fn generate_jit_config(
        &self,
        scope: &Scope,
        req: &JitRequest,
    ) -> impl Future<Output = github::Result<JitConfig>> + Send;
    fn delete_runner(
        &self,
        scope: &Scope,
        id: u64,
    ) -> impl Future<Output = github::Result<()>> + Send;
}

impl Registrar for Client {
    async fn generate_jit_config(
        &self,
        scope: &Scope,
        req: &JitRequest,
    ) -> github::Result<JitConfig> {
        Client::generate_jit_config(self, scope, req).await
    }
    async fn delete_runner(&self, scope: &Scope, id: u64) -> github::Result<()> {
        Client::delete_runner(self, scope, id).await
    }
}

/// Everything a slot needs to know, fixed for its lifetime.
#[derive(Debug, Clone)]
pub struct SlotSpec {
    pub pool: String,
    pub index: u32,
    pub scope: Scope,
    /// Every label (with `self-hosted`, OS and arch unless the pool sets
    /// `generic_labels = false`): JIT adds none.
    pub labels: Vec<String>,
    pub runner_group_id: u64,
    pub name_prefix: String,
    pub host_id: String,
    pub dir: PathBuf,
    /// The runner's whole environment. Nothing is inherited from aulë (§9).
    pub env: BTreeMap<String, String>,
    /// Run the runner as this uid/gid (aulë runs as root). `None` keeps aulë's own.
    pub run_as: Option<(u32, u32)>,
    /// How long a forced stop waits after SIGINT before SIGKILL.
    pub kill_grace: Duration,
}

impl SlotSpec {
    #[must_use]
    pub fn root(&self) -> PathBuf {
        self.dir.join("root")
    }

    #[must_use]
    pub fn runner_name(&self, seq: u64) -> String {
        format!("{}-{}-{}-{seq}", self.name_prefix, self.index, self.host_id)
    }
}

/// How the slot is asked to stop. Sent through a `watch` channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Stop {
    #[default]
    Run,
    /// Stop when idle; a running job finishes first (§5.5).
    Drain,
    /// Stop now, cutting off a running job.
    Force,
}

/// What a slot is doing, for `aule status`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Preparing,
    Registering,
    Idle {
        runner: String,
    },
    Busy {
        runner: String,
        job: String,
    },
    CleaningUp,
}

/// How one cycle ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The runner took a job and the job finished (any result).
    JobDone {
        runner: String,
        job: String,
        result: String,
    },
    /// Stopped (drain or force) before or without a job.
    Stopped { runner: Option<String> },
    /// GitHub refused this runner version: install a newer one (§5.6).
    Outdated { runner: String },
    /// The runner exited without taking a job and wasn't asked to.
    Crashed { runner: String, code: Option<i32> },
    /// A forced stop cut off a running job.
    CutOff { runner: String, job: String },
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    GitHub(#[from] github::Error),
    #[error("slot I/O at {path}: {source}")]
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

pub struct Slot<R> {
    spec: SlotSpec,
    registrar: R,
    seq: u64,
    phase: watch::Sender<Phase>,
}

impl<R: Registrar> Slot<R> {
    pub fn new(spec: SlotSpec, registrar: R) -> Self {
        let (phase, _) = watch::channel(Phase::default());
        Slot {
            spec,
            registrar,
            seq: 0,
            phase,
        }
    }

    #[must_use]
    pub fn spec(&self) -> &SlotSpec {
        &self.spec
    }

    /// Follow this slot's phase.
    #[must_use]
    pub fn phase(&self) -> watch::Receiver<Phase> {
        self.phase.subscribe()
    }

    /// One full cycle with `install`. Returns when the runner has exited and
    /// everything it left is gone, including its GitHub registration.
    pub async fn run_once(
        &mut self,
        install: &Installed,
        mut stop: watch::Receiver<Stop>,
    ) -> Result<Outcome, Error> {
        self.phase.send_replace(Phase::Preparing);
        if *stop.borrow() != Stop::Run {
            return Ok(Outcome::Stopped { runner: None });
        }
        self.prepare(install).await?;

        self.phase.send_replace(Phase::Registering);
        self.seq += 1;
        let name = self.spec.runner_name(self.seq);
        let req = JitRequest {
            name: name.clone(),
            runner_group_id: self.spec.runner_group_id,
            labels: self.spec.labels.clone(),
            work_folder: "_work".into(),
        };
        let jit = self
            .registrar
            .generate_jit_config(&self.spec.scope, &req)
            .await?;
        let runner_id = jit.runner.id;

        let outcome = if *stop.borrow() == Stop::Run {
            self.run_runner(&name, &jit, &mut stop).await
        } else {
            Ok(Outcome::Stopped {
                runner: Some(name.clone()),
            })
        };

        self.phase.send_replace(Phase::CleaningUp);
        // Gone already after an ephemeral job; still registered if stopped while idle.
        let deleted = self
            .registrar
            .delete_runner(&self.spec.scope, runner_id)
            .await;
        let outcome = outcome?;
        deleted?;
        Ok(outcome)
    }

    /// Rebuilds `{dir}/root` from the install, keeping the last `_diag`.
    async fn prepare(&self, install: &Installed) -> Result<(), Error> {
        let (dir, root, src) = (self.spec.dir.clone(), self.spec.root(), install.dir.clone());
        let owner = self.spec.run_as;
        tokio::task::spawn_blocking(move || -> Result<(), Error> {
            std::fs::create_dir_all(&dir).map_err(io(&dir))?;
            let diag = root.join("_diag");
            let prev = dir.join("diag.prev");
            if diag.is_dir() {
                let _ = std::fs::remove_dir_all(&prev);
                std::fs::rename(&diag, &prev).map_err(io(&diag))?;
            }
            if root.exists() {
                std::fs::remove_dir_all(&root).map_err(io(&root))?;
            }
            link_tree(&src, &root)?;
            // The runner writes into its root, so the root and its writable
            // subdirectories belong to the job user. The linked files keep
            // the install's (root-owned, read-only) ownership.
            for d in [&root, &root.join("_work"), &root.join("_diag")] {
                std::fs::create_dir_all(d).map_err(io(d))?;
                if let Some((uid, gid)) = owner {
                    std::os::unix::fs::chown(d, Some(uid), Some(gid)).map_err(io(d))?;
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| Error::Io {
            path: self.spec.root(),
            source: std::io::Error::other(e),
        })?
    }

    // One select loop over exit, output, stop requests and the kill deadline.
    // It gets split up when the supervisor lands and the boundaries are known.
    #[allow(clippy::too_many_lines)]
    async fn run_runner(
        &self,
        name: &str,
        jit: &JitConfig,
        stop: &mut watch::Receiver<Stop>,
    ) -> Result<Outcome, Error> {
        let root = self.spec.root();
        let mut cmd = Command::new(root.join("run.sh"));
        cmd.current_dir(&root)
            .env_clear()
            .envs(&self.spec.env)
            .env(
                "ACTIONS_RUNNER_INPUT_JITCONFIG",
                jit.encoded_jit_config.expose(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);
        if let Some((uid, gid)) = self.spec.run_as {
            cmd.uid(uid).gid(gid);
        }
        let mut child = cmd.spawn().map_err(io(&root))?;
        let pgid = child
            .id()
            .and_then(|p| i32::try_from(p).ok())
            .map(Pid::from_raw);

        let (tx, mut lines) = mpsc::unbounded_channel::<String>();
        if let Some(out) = child.stdout.take() {
            tokio::spawn(pump(out, tx.clone()));
        }
        if let Some(err) = child.stderr.take() {
            tokio::spawn(pump(err, tx.clone()));
        }
        drop(tx);

        let log_path = self.spec.dir.join("runner.log");
        let mut log = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .await
            .map_err(io(&log_path))?;

        self.phase.send_replace(Phase::Idle {
            runner: name.to_owned(),
        });
        let mut seen = Tracker::default();
        let mut sent_int = false;
        let mut kill_at: Option<tokio::time::Instant> = None;
        let mut lines_open = true;

        let status = loop {
            let want = *stop.borrow();
            match want {
                Stop::Drain if seen.job.is_none() && !sent_int => {
                    signal(pgid, Signal::SIGINT);
                    sent_int = true;
                }
                Stop::Force if !sent_int || kill_at.is_none() => {
                    if !sent_int {
                        signal(pgid, Signal::SIGINT);
                        sent_int = true;
                    }
                    kill_at.get_or_insert(tokio::time::Instant::now() + self.spec.kill_grace);
                }
                _ => {}
            }
            let deadline =
                kill_at.unwrap_or_else(|| tokio::time::Instant::now() + Duration::from_secs(3600));
            tokio::select! {
                st = child.wait() => break st.map_err(io(&root))?,
                line = lines.recv(), if lines_open => match line {
                    Some(l) => {
                        let _ = log.write_all(format!("[{name}] {l}\n").as_bytes()).await;
                        if let Some(j) = seen.feed(&l) {
                            self.phase.send_replace(Phase::Busy { runner: name.to_owned(), job: j });
                        }
                    }
                    None => lines_open = false,
                },
                changed = stop.changed() => if changed.is_err() {
                    // Supervisor gone: treat as a forced stop.
                    kill_at.get_or_insert(tokio::time::Instant::now());
                },
                () = tokio::time::sleep_until(deadline), if kill_at.is_some() => {
                    signal(pgid, Signal::SIGKILL);
                    kill_at = Some(tokio::time::Instant::now() + Duration::from_secs(3600));
                }
            }
        };
        // The runner can exit before its last lines are read, so catch up
        // before deciding the outcome. A process the job left behind may hold
        // the pipe open, so: read briefly, kill the group, then read the rest.
        if lines_open {
            lines_open = drain_lines(
                &mut lines,
                &mut seen,
                &mut log,
                name,
                Duration::from_secs(1),
            )
            .await;
        }
        signal(pgid, Signal::SIGKILL);
        if lines_open {
            drain_lines(
                &mut lines,
                &mut seen,
                &mut log,
                name,
                Duration::from_secs(1),
            )
            .await;
        }
        let _ = log.flush().await;

        let runner = name.to_owned();
        let Tracker {
            job,
            result,
            outdated,
        } = seen;
        Ok(match (job, result) {
            (Some(job), Some(result)) => Outcome::JobDone {
                runner,
                job,
                result,
            },
            (Some(job), None) if *stop.borrow() == Stop::Force => Outcome::CutOff { runner, job },
            (Some(job), None) => Outcome::JobDone {
                runner,
                job,
                result: "Unknown".into(),
            },
            (None, _) if outdated => Outcome::Outdated { runner },
            (None, _) if *stop.borrow() != Stop::Run => Outcome::Stopped {
                runner: Some(runner),
            },
            (None, _) => Outcome::Crashed {
                runner,
                code: status.code(),
            },
        })
    }
}

/// The runner's progress, as read from its output.
#[derive(Default)]
struct Tracker {
    job: Option<String>,
    result: Option<String>,
    outdated: bool,
}

impl Tracker {
    /// Records `line`. Returns the job name when a job starts.
    fn feed(&mut self, line: &str) -> Option<String> {
        match parse_line(line)? {
            Event::JobStarted(j) => {
                self.job = Some(j.clone());
                Some(j)
            }
            Event::JobFinished(r) => {
                self.result = Some(r);
                None
            }
            Event::Outdated => {
                self.outdated = true;
                None
            }
        }
    }
}

/// Reads remaining lines until the channel closes or `limit` passes.
/// Returns whether the channel is still open.
async fn drain_lines(
    lines: &mut mpsc::UnboundedReceiver<String>,
    seen: &mut Tracker,
    log: &mut tokio::fs::File,
    name: &str,
    limit: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        match tokio::time::timeout_at(deadline, lines.recv()).await {
            Ok(Some(l)) => {
                let _ = log.write_all(format!("[{name}] {l}\n").as_bytes()).await;
                seen.feed(&l);
            }
            Ok(None) => return false,
            Err(_) => return true,
        }
    }
}

/// Sends each line of `r` to `tx` until either side closes.
async fn pump<T: tokio::io::AsyncRead + Unpin>(r: T, tx: mpsc::UnboundedSender<String>) {
    let mut lines = BufReader::new(r).lines();
    while let Ok(Some(l)) = lines.next_line().await {
        if tx.send(l).is_err() {
            break;
        }
    }
}

fn signal(pgid: Option<Pid>, sig: Signal) {
    if let Some(p) = pgid {
        let _ = killpg(p, sig); // ESRCH: the group is already gone
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Event {
    JobStarted(String),
    JobFinished(String),
    Outdated,
}

/// Recognises the runner's progress lines, e.g.
/// `2026-11-28 13:26:00Z: Running job: test` and
/// `2026-11-28 13:27:10Z: Job test completed with result: Succeeded`.
fn parse_line(line: &str) -> Option<Event> {
    if let Some(i) = line.find("Running job: ") {
        return Some(Event::JobStarted(
            line[i + "Running job: ".len()..].trim().to_owned(),
        ));
    }
    if let Some(i) = line.find(" completed with result: ")
        && line[..i].contains("Job ")
    {
        return Some(Event::JobFinished(
            line[i + " completed with result: ".len()..]
                .trim()
                .to_owned(),
        ));
    }
    if line.contains("is deprecated and cannot receive messages") {
        return Some(Event::Outdated);
    }
    None
}

/// Recreates `src` under `dst` as directories plus hard links (and copied
/// symlinks), skipping aulë's own `.aule-verified` marker.
fn link_tree(src: &Path, dst: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(dst).map_err(io(dst))?;
    for entry in std::fs::read_dir(src).map_err(io(src))? {
        let entry = entry.map_err(io(src))?;
        let (from, to) = (entry.path(), dst.join(entry.file_name()));
        if entry.file_name() == ".aule-verified" {
            continue;
        }
        let ft = entry.file_type().map_err(io(&from))?;
        if ft.is_dir() {
            link_tree(&from, &to)?;
        } else if ft.is_symlink() {
            let target = std::fs::read_link(&from).map_err(io(&from))?;
            std::os::unix::fs::symlink(target, &to).map_err(io(&to))?;
        } else {
            std::fs::hard_link(&from, &to).map_err(io(&to))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Event, parse_line};

    #[test]
    fn parses_runner_progress_lines() {
        assert_eq!(
            parse_line("2026-11-28 13:26:00Z: Running job: test"),
            Some(Event::JobStarted("test".into()))
        );
        assert_eq!(
            parse_line("2026-11-28 13:27:10Z: Job macos-tests completed with result: Succeeded"),
            Some(Event::JobFinished("Succeeded".into()))
        );
        assert_eq!(
            parse_line(
                "An error occurred: Runner version v2.333.0 is deprecated and cannot receive messages."
            ),
            Some(Event::Outdated)
        );
        assert_eq!(parse_line("2026-11-28 13:25:42Z: Listening for Jobs"), None);
    }
}
